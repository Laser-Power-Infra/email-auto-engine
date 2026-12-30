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

### A mailbox without 2-Step Verification: sign in with Google

An app password exists only while the mailbox has 2-Step Verification. A mailbox without it logs in with a **Google sign-in** (OAuth): its owner signs in once on Google's own page and allows the engine to read the mail. The engine keeps the token Google gives for that, never the password. This is only for a `flow = "laserpower"` mailbox, which is only read. A sales mailbox also sends mail, with its app password, so it keeps 2-Step Verification.

Once, for all mailboxes: `.env` holds `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` (the client of the Drive login, section 10). In Google Cloud Console → Google Auth Platform → Audience, that project must be **In production** (or **Internal**). In **Testing** Google cancels every sign-in after 7 days.

For each mailbox, on a PC with a browser, in the project folder:

```
.\mail-login.ps1 puja.agarwal@laserpowerinfra.com LASER_PUJA_TOKEN
```

1. A browser opens Google's sign-in page. The owner signs in as that mailbox and clicks **Allow**, with the mail access ticked. If Google first says it has not verified the app: Advanced → Go to the app.
2. The script checks that the right mailbox signed in and writes the line `LASER_PUJA_TOKEN=...` in `.env`.
3. In `config.toml`, in that mailbox's block, put `token_env = "LASER_PUJA_TOKEN"` in place of its `password_env` line.
4. Test it with `--check` (section 3). Only then turn 2-Step Verification off for the mailbox.
5. On the server: the same line in `.env.production`, the same change in `config.toml`, then `docker compose up -d --force-recreate email-auto-engine`.

**When the sign-in stops.** Google cancels it when the mailbox's password is changed, when the owner removes the engine's access in the Google account, or after six months without use. The log then says `Google login (LASER_PUJA_TOKEN): the sign-in is no longer valid`, for that mailbox only; the others go on. Run the script again and repeat step 5. If Google says the access is blocked by the administrator, the Workspace admin must allow the client (Admin console → Security → API controls → App access control, mark it Trusted).

## 2. Fill in the two settings files

1. Copy `.env.example` to `.env` and paste the app passwords (`MAILBOX_A_PASSWORD`, `MAILBOX_B_PASSWORD`) and, for the sales register, a Smartsheet token as `SMARTSHEET_API_TOKEN`. Only if you switch the LLM step on, also paste a Claude API key from <https://platform.claude.com> as `ANTHROPIC_API_KEY`. `.env` is never committed.
2. Copy `config.example.toml` to `config.toml`. For each mailbox set the address, `host = "imap.gmail.com"`, the senders to keep, and whether to read Trash. A Laser Power mailbox, whose sent mails go to a POST API and whose Inbox mails are saved by category, gets `flow = "laserpower"`, `sent_to` and `categories` instead (see section 9). Fill in `[smartsheet]`, or delete that block to only collect mails. Leave `[analysis]` commented out to run without any LLM.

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

**The tables page.** A read-only web page, in the freight bill desk's look, with three tabs:
- **Mails:** newest first, 50 per page, with a filter for mailbox and category and a search on subject or sender. Click a mail to see its text, its files with their Drive links, and the register row it proposed.
- **Sent to API:** the `relayed` notes: what was sent, and the API's answer for what was not.
- **Folders:** how far each folder was read.

It never gives out the full original mail (`raw`) or the mail's HTML, only the plain text.

- **On the server:** `http://<server-IP>:4185/`, the same port as the GTP feed. It is always on while the engine runs.
- **From a PC, without reading any mail:** run `iex "$run -p 4185:8080 rust:1 cargo run -- --ui"`, then open `http://localhost:4185/`.
- **No login**, like the freight bill desk: anyone who can reach the port can read the mails. Keep port 4185 closed to the internet.

Or open the database of `DATABASE_URL` with any Postgres program. On the server:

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

-- attachments of a mail, and where each one is (drive_link opens it; with [drive] the file is not in the database, and from 29 Dec 2026 not in emails.raw either)
SELECT filename, kind, size_bytes, drive_link FROM attachments WHERE email_id = 1;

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

## 7. Run on the server

The server runs the same engine from an image that GitHub Actions builds (`.github/workflows/deploy.yml`): every push to `main` runs the unit tests, builds `ghcr.io/laser-power-infra/email-auto-engine`, and the server's self-hosted runner pulls it into `D:/email-auto-engine` (`docker-compose.yml`). The heavy build never runs on a developer PC.

Without `write = true` it is a **dry run**: nothing is written to Smartsheet (see "Write to Smartsheet" below). For every mail that becomes a row, the console shows what the entry form would send: its fields, one per line, with the files it carries, and the item rows as a table (the item name last, so the columns stay in line). A field the engine does not fill (the Docket No is Smartsheet's own number, the UIC box stays unchecked) is left empty.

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
     LASER_PUJA_TOKEN=<Google sign-in token of a mailbox with token_env, copied from the PC's .env (section 1)>
     GOOGLE_CLIENT_ID=<needed for a token_env mailbox and for Drive>
     GOOGLE_CLIENT_SECRET=<the same>
     SMARTSHEET_API_TOKEN=<token>
     CLAUDE_API_KEY=<key, only if [analysis] is on in config.toml>
     ```
   - `config.toml`: as on the development PC. Without `since` lines it reads only mails that arrive after its first start.
3. Push to `main` (or re-run the workflow). The deploy job stops with a message while one of the two files is missing.

| What | Command (in `D:/email-auto-engine`) |
|---|---|
| Watch it | `docker compose logs -f email-auto-engine` |
| Only the row headers, with WRITE or HOLD | `docker compose logs email-auto-engine \| Select-String "\[mail "` |
| Match with what people entered | `.\compare.ps1 -Since 2026-12-15 -DbUser <user>` |
| Stop / start | `docker compose stop email-auto-engine` / `docker compose up -d` |

### Write to Smartsheet

With these two lines in `[smartsheet]` the dry run ends, and every new WRITE row goes into the sheets, one mail at a time, in the same cycle as its analysis:

```toml
item_sheet = 5887687107235716   # SALES ENQUIRY ITEM LIST ERP 11
write      = true
```

For each mail (`src/gmail/write.rs`):

1. **Register row** in "Sales Enquiry 3", with the fields the entry form fills: enquiry date, party, email, subject, Reference No, contact person and number. It goes right under the last row that has a Docket No, as a form row does, so Smartsheet copies that row's formulas (Account Holder, Duplicate no, ...) into it. Smartsheet gives it the Docket No. Tender/ Purchase and the UIC box stay empty, as with the form. The rows show the token's user (puja.agarwal) as "Created By".
2. **Item rows** in the item list, under that Docket No: DOCKET NO., PARTY ITEM NAME, QTY, Unit. Only the items with a clear quantity and unit go in; an unclear one is left out, and the row shows it in the log.
3. **Files** on the register row: the mail's print `Gmail - <subject>.pdf` (made by the engine in Gmail's print layout, text only), then the mail's own files, without the pictures inside the body. A dash or quote in a file name is made plain (`–` becomes `-`).

4. **Utility, STATE, Country** on the item rows, later: the register's "Utility (Marketing Team)" is empty when the row goes in, and marketing fills it afterwards. Twice an hour (every 30 minutes, and once right after a start) the engine looks at the register rows it wrote in the last 30 days; once one has a Utility, it is copied to the docket's item rows, with the STATE and Country people chose most often with that Utility in the item list (TPWODL: Odisha / India, PFCCL: UNIVERSAL / India). Only empty cells are filled; what a person entered stays. A Utility nobody used before gets no STATE or Country. Then the mail is `done`. Log: `[mail 1072] Smartsheet: ENQ-22561-25-26, Utility … / Gujarat / India filled in 2 item row(s)`. An Open Market export gets UNIVERSAL / India, the usual pair; a person changes it to EXPORT and the country.

What is not written:

- A **HOLD** row (no party from the dropdown, no reference number): it waits for a person, or with `ask_party_cc` the forwarder is asked (below).
- A **later mail of a thread** that already has a row (a reminder).
- The **same enquiry again**: `duplicate`, with `same_as` the first mail (below).
- A row whose **Reference No is already in the register**: someone entered it by hand. It is noted `refused` with the Docket No found.
- Mails analysed **before** `write = true`: they never come through that point again.

Each stage is noted in `emails.write_state` (`waiting`, `submitted` with the form, `row`, `items`, `written`, `done`, or `refused`; also `duplicate`, `ask_party` and `party_asked`), with `docket_no`, `sheet_row_id` and `write_note`, so a stage that went through is never done twice. If Smartsheet cannot be reached, the mail waits and goes on from where it stopped in the next cycle.

```sql
SELECT id, write_state, docket_no, write_note, subject FROM emails WHERE write_state IS NOT NULL ORDER BY id DESC;
UPDATE emails SET write_state = 'waiting' WHERE id = …;   -- put one mail (a HOLD a person fixed, or a refused one) in line
```

`--write` runs only the write step once, for the mails in line, without reading or analysing any mail: `iex "$run rust:1 cargo run -- --write"`.

### Write through the form

An Editor may not fill the register's locked columns (Enquiry Date, Party Name, ...) through the API; Smartsheet answers `CANT_EDIT_LOCKED_COLUMN`. The entry form may. With this line in `[smartsheet]` the register row goes in through the form, the way staff enter it:

```toml
form = { url = "https://app.smartsheet.com/b/form/019763de06017a5e8d1903c7ea348563", filler = "http://email-form-filler:3000" }
```

- The **form filler** (`form/fill.js`, its own container `email-form-filler`, no port) is a Chromium logged in as `ACCOUNT_EMAIL` with `ACCOUNT_PASSWORD` from `.env.production`: work email, "More sign-in options", "Sign in with email and password". It logs in again by itself when the session ends.
- Step 1 then becomes: the form gets the 7 fields, and its **File Upload** gets the mail's print `Gmail - <subject>.pdf` and the mail's own files. Smartsheet puts the row in and numbers it; the engine finds it by its Reference No at the end of the register to get the Docket No. Step 2 (items) uses the API as before; step 3 is only for files past the ninth: the form takes fewer than 10 files, so the rest are attached to the row by the API.
- Once Submit is clicked the mail is noted `submitted` and is never sent to the form again. If the row does not turn up within a minute it is noted `refused` ("check it by hand"), so a doubt never makes a second row.
- A party the form's list does not have, an empty field, or a file the form will not take: `refused`, left for a person. A failed login or a changed page: nothing was submitted, the mail waits for the next cycle and the form filler's log says why.
- Nobody sees the browser, so its log shows every step: the form opened, the login, each file attached, each field with what was typed, Submit, and what Smartsheet showed after it (or where it stopped). Read it with `docker compose logs -f email-form-filler`. The page after the last submit and after the last failure are kept as pictures: `docker cp email-form-filler:/tmp/last.png .` (or `/tmp/failed.png`).

### The same enquiry twice, and corrections

The same customer mail often reaches the entry mailbox twice: forwarded by two people, or sent again by the customer to other addresses. Each forward prints the customer's time in its own time zone (UTC or India), so the Reference No differs and the register check does not see it. Before a row is proposed (`src/gmail/repeat.rs`), the engine looks at the customer's other enquiries of the 3 days before:

- **Same subject and the same moment** (same time, or exactly 5 h 30 m apart, 2 minutes either way): the same enquiry, no LLM needed.
- **Otherwise** the LLM reads both mails (subject, start of the text, items) and answers *same*, *correction* or *new*.
- *same*: the mail is noted `duplicate`, with `same_as` = the first mail, and is never written. Log: `[mail 1122] same enquiry as mail 1113 (ENQ-22583-25-26), not entered again`.
- *correction* (changed quantities or items, "Corrected enquiry"): it is entered as a new docket, its subject starting with `Correction of ENQ-…:`, and `same_as` = the mail it corrects.
- *new*: entered as usual. When unsure the LLM answers new: a missing entry costs more than a double one.

### Party not in the list: ask on the mail

With these lines in `[smartsheet]`, a row held only because its party is not in the Party Name list is not left silent (`src/gmail/party.rs`):

```toml
ask_party_cc     = "enquiry@laserpowerinfra.com"
ask_new_party_to = "aniruddha@laserpowerinfra.com"
new_party_via    = ["sales@laserpowerinfra.com", "info@laserpowerinfra.com"]
```

1. The engine answers on the mail's own thread, once ("Re: <subject>"), from the entry mailbox, in one of two ways:
   - **Flow 1**, to the person who forwarded it, with `ask_party_cc` in Cc: "Dear Sir/Madam, Please arrange to open a party code for this trailing mail enquiry, as the party is not available in our system." Then the party as written, the email, the subject and the closest names of the list.
   - **Flow 2**, when the forwarded chain holds a mail from or to one of `new_party_via` (a new party that came in through a shared inbox): only to `ask_new_party_to`, no Cc: "Dear Sir, With reference to the trailing email enquiry, the party is currently not available in our system. However, as this is a new party, kindly allocate the enquiry to one of our account holders for further processing." He gives it to an account holder on that trail.

   Under the text the trailing mail is quoted (its From, Date, Subject and text). The wordings are `ASK_FORWARDER` and `ASK_NEW_PARTY` at the top of `party.rs`. It is sent through Gmail's SMTP with the mailbox's app password (`password_env`), so nothing new goes in `.env`. Log: `[mail 1123] asked puja.agarwal@laserpowerinfra.com (Cc enquiry@laserpowerinfra.com) to open the party, by a reply on the mail`. The mail is `party_asked`.
2. Someone opens the party in Smartsheet and writes its name on the trail. Only then the engine reads the Party Name list fresh, finds the name in that mail's own text (not the quoted part), by rules or else by the LLM from a short list, and puts the row in line (`waiting`) with its Reference No. Log: `[mail 1123] party SUDHIR POWER PROJECTS LIMITED from the reply of … (mail 1150); entry form next`.
3. Every mail of the trail is known by the question's Message-ID in its headers (In-Reply-To or References), however deep in the trail it is, and is noted `answer` (`answer_to` = the asked mail); none becomes an enquiry. Colleagues who are not in `senders` (the account holders) are read too, but only for such mails. A mail that names no party of the list is logged and the engine waits for the next one. There is no reminder.

Only rows held after the lines are set are asked about; older HOLD rows stay as they were. The trail must keep the entry mailbox in To or Cc (reply all), and its mails must reach the folder the engine reads (for laserentry: Trash).

### Follow one mail in the log

Every mail gets its number when it is saved, and every later step names it: `saved as mail 317`, then `[mail 317] …` for the register row, the Smartsheet write and the WhatsApp message. Its Drive files are listed right under the save line and start with the same number. On the server:

```
docker logs email-auto-engine 2>&1 | grep -w "mail 317"
```

```
    12-19 14:18  saved as mail 317: enquiry@laserpowerinfra.com | Fwd: Enquiry for Rates of Cable
        on Drive: Spec.pdf https://drive.google.com/file/d/…/view
        on Drive (the mail as PDF): Gmail - Fwd_ Enquiry for Rates of Cable.pdf https://drive.google.com/file/d/…/view
        3 picture(s) inside the body (logos) left out
[mail 317] Sales Enquiry 3: WRITE
[mail 317] Smartsheet: register row added
[mail 317] Smartsheet: ENQ-22551-25-26, 1 item row(s) added
[mail 317] Smartsheet: attached Gmail - Fwd_ Enquiry for Rates of Cable.pdf
[mail 317] Smartsheet: attached Spec.pdf
[mail 317] written to Smartsheet as ENQ-22551-25-26 | Enquiry for Rates of Cable
```

A Laser Power mail shows `saved as mail 320, tender_clarification: …` and then `[mail 320] WhatsApp message on the queue …`; a sent mail shows `saved as mail 321, send_armouring` and then whether the API took it.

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
| `send_armouring` | **Inbox** mails that one of our own people sent to a `sent_to` address: a colleague's forward to the entry mailbox that reached this mailbox (Puja, 24-Dec-26). "Our own people": `relay_inbox_from`, by default the mailbox's own domain (`@laserpowerinfra.com`). The customer's own mail is not sent. The first look starts at the last two days' mails | yes | yes, with their files |

Real time: only mails that arrive (Inbox) or are sent (Sent) after the engine's first start are read. A `since` date reads the past from that date on instead. Both folders are opened read-only.

**Each mailbox has its own lists.** There can be several Laser Power mailboxes. Each has its own block in `config.toml`, with its own password line, its own `categories` and its own `sent_to`. The engine works on one mailbox at a time and uses only that mailbox's lists. In the example below, auction mails are taken only from the first mailbox and clarification mails only from the second: a clarification mail in the first mailbox's Inbox is not saved, because that mailbox has no such category. In the database the column `mailbox` says which mailbox a mail came from.

```toml
# Its auction mails are saved, and its sent mails go to the API.
[[mailbox]]
address      = "someone@laserpowerinfra.com"
flow         = "laserpower"
host         = "imap.gmail.com"
password_env = "MAILBOX_B_PASSWORD"
sent_to      = ["entry.mailbox@gmail.com", "enquiry@laserpowerinfra.com"]
categories = [
    { name = "reverse_auction", words = ["RA", "Reverse Auction", "Auction"], not_from = ["superprocure"], whatsapp = { sender = "puja", to = "120363000000000000@g.us" } },
]

# Only its tender clarification mails are saved. No `sent_to`, so its Sent folder is not read.
[[mailbox]]
address      = "sales@laserpowerinfra.com"
flow         = "laserpower"
host         = "imap.gmail.com"
password_env = "MAILBOX_C_PASSWORD"
categories = [
    { name = "tender_clarification", words = ["Clarification", "Required document"] },
]

[laserpower]
post_url    = "https://your-server/api/laserpower/sent-mail"
api_key_env = "LASERPOWER_POST_KEY"   # name of the line in .env that holds the key

[whatsapp]
queue_url_env = "AMQP_URL"            # name of the line in .env that holds the messaging queue's address
```

A mailbox needs at least one of the two lists. Without a `sent_to` list, or without the `[laserpower]` block, the Sent folder is not read. Without `categories` the Inbox is not read.

**The Inbox categories.** Every cycle the engine reads the headers of the mails that arrived since its last look, and saves the mails whose **subject** fits a category. The body is not looked at: words like "clarification" stand in too many signatures and newsletters.

- A word fits as a whole word, and capitals do not matter: `RA` fits "RA Notification" and "Fwd: RA-2", not "Rate". `Auction` does not fit "Auctions"; add that word if it is wanted.
- `not_words` (optional) leaves subjects out that also hold one of these words: `payment` and `bill` keep "Process payment of … RA-05" (a running-account bill) out of `reverse_auction`.
- `not_from` (optional) leaves senders out: a mail whose sender address holds one of these texts never gets the category. `superprocure` keeps SuperProcure's "Auction Start Notification" mails (transport) out of `reverse_auction`. Such a mail is not saved.
- A subject that fits two categories gets the first one of the list.
- A mail of this mailbox is saved only with a category. The category is never empty and never `other`: a mail that fits no rule is not saved.
- To change a category, change its words in `config.toml` and restart. The new words count for mails that arrive from then on. To read the Inbox again from a date: set `since` to it, then `DELETE FROM folder_state WHERE mailbox = '<address>' AND folder = 'INBOX';` (a mail already saved is not saved twice).

**A WhatsApp message for a new mail.** A category with a `whatsapp` part tells every newly saved mail once on WhatsApp. The engine does not send it itself: it puts one message on the messaging queue of the notification service (exchange `notifications`, the address in the `.env` line that `[whatsapp] queue_url_env` names), and that service sends it. A category without the part sends nothing.

- **The LLM checks each mail first.** The subject words also catch newsletters and news ("SECI announces results of 1.2 GW FDRE auction"), so before a mail goes on the queue the LLM of `[analysis]` reads its sender, subject and text and says whether it is really about the category (an auction notice from a buyer or portal; a clarification on a tender between the buyer and us). Only a yes is sent. A no sets the mail's status to `not_told`, with the LLM's reason in `error`, and the log says `not told on WhatsApp, the LLM check says …`. If the LLM cannot be reached the mail waits for the next cycle. Such a category needs the `[analysis]` block.
- `sender` is the number it is sent from, by the notification service's names: `puja` or `reminder_engine`. `to` is a group id (`1203...@g.us`) or a phone number with country code, digits only. The notification service's lookup page lists the group ids: `http://<server>:6025/whatsapp/groups?sender=puja`.
- The text is a title made from the category's name, then the subject, the sender and the date:

  ```
  *Reverse Auction mail*
  *Subject:* REVERSE AUCTION for Award of work ...
  *From:* buyer@customer.in
  *Date:* 18 Dec 2026, 09:56
  ```

- With `pdf = true` (the `whatsapp` part of `reverse_auction`) the mail goes as WhatsApp documents instead: its attached PDF with the text above as caption, plus the auction no. and NIT when the mail names them (a further attached PDF follows with its name only); a mail without an attached PDF goes as its PDF print with that caption. This needs the notification service's `whatsapp_document` type with `file_base64` (the file goes inside the message, so it needs no public link). The queue's web API takes at most 20 MiB a request, so a PDF over about 15 MB, or a file that is not a PDF, goes as its Drive link in the caption. Raise `management.http.max_body_size` on the queue and `QUEUE_BODY_BYTES` in `src/laserpower/whatsapp.rs` together for bigger files (the cap is 20 MB).
- Only mails of the last day are told: switching a category's `whatsapp` part on (or back on) never sends its old mails.
- A mail is told once: when the queue has taken the message, the mail is marked (`emails.notified_at`). If the queue cannot be reached, the mail stays unmarked and the message goes in a later cycle. To tell a mail again: `UPDATE emails SET notified_at = NULL WHERE id = …` (the notification service may drop it as a repeat for some time, since the message of one mail always has the same `id`).
- Whether the message reached WhatsApp is the notification service's matter; its log names every message by `id`.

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

**What the engine does with other answers:** send and forget. Any other answer, or none (API down), is noted with the mail (`relayed.result`, with what the API said), named in the log, and the mail is not tried again.

A mail that makes the engine crash is tried 3 times, then set aside and named in the log.

To send a mail again (one the API did not take, or all of them to a new API), delete its note; the next cycle sends it:

```sql
SELECT uid, subject, result, at FROM relayed ORDER BY at DESC;   -- the notes
DELETE FROM relayed WHERE uid = 12345;                           -- send this one again
```

Google blocks an account's IMAP for about a day after 2,500 MB of downloads in a day. The engine stops for the day at 1,500 MB per mailbox. With a recent `since` date this is never reached; it matters only when `since` is set years back.

## 10. Files on Google Drive

With a `[drive]` block every file of a new mail goes to one folder of Puja's Google Drive, and the `attachments` row keeps its link instead of the file. This covers all three mailboxes. Mails saved before stay as they were, with the file in `data`.

- **Folder:** `Email engine`, with one subfolder per mailbox. A file is named `<mail id> - <file name>`. The folder is shared as "anyone with the link can view", and what is put inside it is shared the same way.
- **Row:** `drive_file_id` and `drive_link` (the link opens the file in Drive). `data` stays empty and `size_bytes` keeps the size. `kind` is `file`, or `print` for a laserentry mail's PDF print ("Gmail - subject.pdf"): every laserentry mail gets one, so a mail without attachments still has a file to open.
- **Logos** placed inside the body are not uploaded. Their row has no data and no link.
- **When Drive fails:** an upload error (login, network, Drive down) leaves the mail unsaved and the folder's mark unmoved, so the next cycle tries again; nothing is lost. A file Drive refuses outright (`400`) is kept in `data` instead, and the log says so.
- **Files are on Drive only (from 29 Dec 2026):** once every file of a mail is on Drive, the saved mail (`emails.raw`) keeps only its headers, texts and the pictures inside the body; the files' contents are taken out (a 31 MB mail becomes about 50 KB). `raw_hash` is still the hash of the mail as received, so a mail is never saved twice. Mails saved before that date keep their files.
- **Who reads the files:** the analysis, the WhatsApp step, the Smartsheet write and the party question fetch each file from Drive when they need it (`db::parsed`). If Drive cannot give a file, that step waits and tries again next cycle; the analysis does not count it as a failed try. The GTP feed fetches a Drive file and serves it as before, and it does not list the print.
- **Login:** the OAuth client and refresh token of Puja's account in `.env` (`GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GOOGLE_REFRESH_TOKEN`; scope `drive.file`, so the engine sees only what it made). The engine logs in once at the start and stops there if the login or the folder is wrong.
- **Setup, once:** `cargo run -- --drive-setup` makes the folder and prints the `[drive]` block for `config.toml`.

```sql
-- the files of a mail, with their links
SELECT a.id, a.kind, a.filename, a.drive_link FROM attachments a WHERE a.email_id = 1 ORDER BY a.id;
```

## How the engine works, step by step

Every flow below, in the order things happen. The code behind each step is listed in the [Code map](#code-map) at the end.

### Overview: three mailboxes, and where their mails end up

```mermaid
flowchart LR
    A["laserentry.one@gmail.com<br/>sales enquiries forwarded by our staff"] --> A1["Read the enquiry"]
    A1 --> A2["Sales Enquiry 3 register<br/>+ item list in Smartsheet"]
    A1 --> A3["Files and the mail's print<br/>on Google Drive"]
    A1 -.->|"party not in our list"| A4["Mail to our staff<br/>to open the party"]
    B["puja.agarwal@ Inbox<br/>reverse auction mails"] --> B1["Saved in the database"]
    C["puja.agarwal@ Sent<br/>mails to laserentry / enquiry@"] --> C1["Sent once to the POST API"]
    D["sales@ Inbox<br/>tender clarification mails"] --> D1["Saved, and a WhatsApp<br/>message to the group"]
    A2 --> T["Tables page: every saved mail,<br/>its files and its row"]
    B1 --> T
    C1 --> T
    D1 --> T
```

1. **laserentry.one@gmail.com:** our staff forward customer enquiries here. Each one becomes a row in the Sales Enquiry 3 register, with its items in the item list.
2. **Puja's Inbox:** reverse auction mails are kept.
3. **Puja's Sent folder:** mails she sends to laserentry or enquiry@ go to the POST API.
4. **sales@ Inbox:** tender clarification mails are kept and told to the WhatsApp group.
5. Everything saved can be seen on the tables page.

### 1. A sales enquiry, from the mailbox to the item list

```mermaid
flowchart TD
    S1["Step 1: every 2 minutes, look in laserentry's Trash<br/>for mails that came since the last look"] --> S2{"Step 2: is the sender<br/>one of our staff on the list?"}
    S2 -->|"no"| X1["Leave it"]
    S2 -->|"yes"| S3["Step 3: save the mail and its files.<br/>Files and the mail's print go to Google Drive"]
    S3 --> S4["Step 4: read the mail by fixed rules: who the customer is,<br/>their email, subject, time, contact person and number,<br/>party from our list, item table"]
    S4 --> S5{"Step 5: is a field still empty?"}
    S5 -->|"yes"| S6["Step 6: ask the AI for those fields only:<br/>first the mail text, then the attachments<br/>part by part until the items are found"]
    S5 -->|"no"| S7
    S6 --> S7{"Step 7: did this customer send the same<br/>enquiry in the last 3 days?"}
    S7 -->|"same enquiry"| X2["Skip it: not entered again"]
    S7 -->|"a corrected one"| S7b["Enter it with 'Correction of ENQ-…'<br/>in the subject"]
    S7 -->|"new"| S8
    S7b --> S8{"Step 8: is the party<br/>in our party list?"}
    S8 -->|"no"| P["Go to flow 2: ask our staff<br/>to open the party"]
    S8 -->|"yes"| S9{"Step 9: is this Reference No<br/>already in the register?"}
    S9 -->|"yes"| X3["Left for a person"]
    S9 -->|"no"| S10["Step 10: fill the Sales Enquiry 3 form like a person does:<br/>date, party, email, subject, Reference No, contact,<br/>with the mail's print and its files. Submit"]
    S10 --> S11["Step 11: find the new row in the register<br/>and take its Docket No"]
    S11 --> S12["Step 12: add the items to the item list<br/>under that Docket No: item name, quantity, unit"]
    S12 --> S12b["Step 12b: a reply on the mail, to its sender, Cc Chandan:<br/>'Docket created successfully. Please refer to<br/>the docket number ENQ-…', with a NOTE of what to check"]
    S12 --> S13["Step 13: every 30 minutes, once marketing fills the register's Utility,<br/>copy the Utility, STATE and Country into the item rows"]
```

1. Every 2 minutes, look in laserentry's Trash (the mailbox is full, so mails land there) for new mails.
2. Keep only mails from our staff on the senders list.
3. Save the mail and its files; the files and the mail's print go to Google Drive.
4. Read the mail by fixed rules: customer, email, subject, time, contact, party, items.
5. Check whether any field is still empty.
6. If so, the AI reads the mail, then the attachments, for those fields only. This saves cost.
7. If the customer sent the same enquiry in the last 3 days (often forwarded by two people), skip it. A corrected one is entered as a correction.
8. If the party is not in our list, ask our staff (flow 2).
9. If the Reference No is already in the register, someone entered it by hand: leave it.
10. Fill the Sales Enquiry 3 form with the details, the mail's print and its files, and submit it.
11. Find the new row and its Docket No.
12. Add the items to the item list under that Docket No. Then laserentry replies on the mail (same thread, to its sender, Cc chandan@laserpowerinfra.com): "Docket created successfully. Please refer to the docket number ENQ-…". When something was not clear the reply ends with "NOTE, please check:" and one line for each: an item left out of the item list because its quantity or unit is not clear, an item list that was not read or may be incomplete. Once per mail (`emails.docket_told_at`); a failed send is tried again next cycle. The wording is `docket_text` in `party.rs`. Enquiries that came before 30 Dec 2026 got no reply.
13. Later, once marketing fills the Utility, copy it with the usual STATE and Country into the item rows.

### 2. Party not in our list: ask on the mail

```mermaid
flowchart TD
    Q1["Step 1: the enquiry is held: its party is not in our list"] --> Q2{"Step 2: did the customer write<br/>to info@ or sales@?"}
    Q2 -->|"yes: a new party"| Q3["Step 3a: reply on the mail to Aniruddha only:<br/>'kindly allocate the enquiry to one of our account holders'"]
    Q2 -->|"no"| Q4["Step 3b: reply on the mail to the colleague who forwarded it, Touhid in Cc:<br/>'please arrange to open a party code for this trailing mail enquiry'"]
    Q3 --> Q5["Step 4: wait. The account holder opens the party in Smartsheet<br/>and writes its name on the same mail trail, keeping laserentry in reply all"]
    Q4 --> Q5
    Q5 --> Q6["Step 5: a mail on that trail comes in. It is never taken for a new enquiry"]
    Q6 --> Q7["Step 6: read the party list from Smartsheet again, fresh"]
    Q7 --> Q8{"Step 7: is a party of the list<br/>named in the reply?"}
    Q8 -->|"no"| Q5
    Q8 -->|"yes"| Q9["Step 8: set the party and the Reference No,<br/>and go back to flow 1, step 9: Reference No check, then the form"]
```

1. The enquiry is held because its party is not in our list.
2. If the customer wrote to info@ or sales@, it is a new party: the question goes to Aniruddha only, to give it to an account holder.
3. Otherwise the question goes to the colleague who forwarded it, with Touhid in Cc.
4. The question is a reply on the mail, with the enquiry quoted under it. It is asked once, with no reminder.
5. Someone opens the party in Smartsheet and writes its name on the same trail.
6. That mail is read, never entered as an enquiry. The party list is read fresh, and the party found in the reply is set.
7. The enquiry goes on to the Reference No check and the entry form (flow 1, steps 9 and 10).

### 3. A colleague asks "entry in smartsheet" with a PDF, or as "Enquiry to Quote - <party>"

```mermaid
flowchart TD
    E1["Step 1: a colleague's own mail, no customer mail inside,<br/>says 'entry in smartsheet' and has a PDF, for example a railway NIT,<br/>or its subject is 'Enquiry to Quote - PARTY'"] --> E2["Step 2: read the PDF: the AI finds the party in our list,<br/>the contact and the items"]
    E2 --> E3["Step 3: the colleague's email stands in as the enquiry's email,<br/>the mail's subject is the subject"]
    E3 --> E4["Step 4: on as in flow 1, step 7: same enquiry check,<br/>party check, entry form, item list"]
```

1. A colleague writes "entry in smartsheet" and attaches the tender or enquiry PDF.
2. The PDF is read: the party (picked from our list), the contact and the items.
   - "Enquiry to Quote - <party>" (Aniruddha's mails): no PDF is needed, the items may be in the body. The party is the one named in the subject when our list writes it the same way; otherwise the AI picks it from the names that look like it, and a party not in our list is asked about (party check). A "Re: Enquiry to Quote" reply is no request.
3. The colleague's email is used as the enquiry's email, as for GeM dockets. Our own address is never used to look up the party.
4. From there it goes like any enquiry: duplicate check, party check, form, items.

### 3b. The tender team asks "Create a docket for <authority> | tender No. …" (lasertender.one@gmail.com)

```mermaid
flowchart TD
    T1["Step 1: a mail whose subject starts with<br/>'Create a docket for AUTHORITY | tender No. …'"] --> T2["Step 2: a Laser Tender row at once, no item list:<br/>party = the authority, the sender's email, the whole subject,<br/>contact = the 'Assigned To' name"]
    T2 --> T3{"Step 3: is the authority in our party list?"}
    T3 -->|"yes"| T4["Entered, with the mail's print and files"]
    T4 --> T10["Step 4: a reply on the request, to its sender, Cc Chandan:<br/>'Docket created successfully. Please refer to<br/>the docket number ENQ-…'"]
    T3 -->|"no"| T5["The sender is asked for the party (flow 2)"]
    T6["A 'Re:' on it that says 'do not create'<br/>or 'not participating'"] --> T7{"Is the request already entered?"}
    T7 -->|"no"| T8["The request is refused: never entered"]
    T7 -->|"yes"| T9["Its register row is deleted<br/>(write_state cancelled)"]
```

1. Ram Mohan Roy's mails: the authority in the subject is the party when our list writes it the same way (case, spaces, "LIMITED" and a short form in brackets aside). Otherwise the sender is asked for the party.
2. The Reference No is made as for any enquiry (party + date and time of the mail). Nothing waits: the row goes in within minutes.
3. Any "Re:" on such a request is never an enquiry. One that calls the docket off ("Please do not create any docket", "not participating") stops the request if it is not entered yet, or deletes its register row if it is. The log says `called off: ENQ-… deleted from the register`.
4. Once the row has its Docket No, laserentry replies on the request (same thread, to the sender, Cc chandan@laserpowerinfra.com): "Docket created successfully. Please refer to the docket number ENQ-…". Once per mail (`emails.docket_told_at`); a failed send is tried again next cycle. Log: `[mail 1323] told lasertender.one@gmail.com that ENQ-22648-25-26 is created`. Dockets made before 30 Dec 2026 got no reply. A docket called off after the reply gets no second mail.

### 4. Reverse auction mails (Puja's Inbox)

```mermaid
flowchart TD
    R1["Step 1: every 2 minutes, look at new mails in Puja's Inbox"] --> R2{"Step 2: does the subject say RA,<br/>Reverse Auction or Auction?<br/>Not from SuperProcure"}
    R2 -->|"no"| R0["Leave it"]
    R2 -->|"yes"| R3["Step 3: save it as reverse_auction,<br/>with its files on Drive"]
    R3 --> RC{"Step 3b: the LLM reads the mail:<br/>is it really an auction notice?"}
    RC -->|"no, e.g. a newsletter"| R9["No WhatsApp (status not_told)"]
    RC -->|"yes"| R4["Step 4: read the auction no. and NIT from the mail"]
    R4 --> R5{"Step 5: does the mail have<br/>an attached PDF?"}
    R5 -->|"yes"| R6["WhatsApp to the group: the attached PDF,<br/>the details as its caption"]
    R5 -->|"no"| R8["WhatsApp to the group: the mail's PDF print,<br/>the details as its caption"]
    R3 -.-> R7["Next, planned: read the NIT from a scanned PDF"]
```

1. New mails in Puja's Inbox are checked by subject: RA, Reverse Auction or Auction. SuperProcure transport notices, and bill payments ("payment … RA-05"), are left out.
2. A match is saved as reverse_auction, with its files.
   Then the LLM reads it: only a real auction notice goes on WhatsApp, not a newsletter or news item that has the word "auction".
3. The auction or event number and the NIT number are read from the subject and text when they are written there.
4. A mail with an attached PDF: that PDF goes to the WhatsApp group with the caption (subject, sender, date, auction no., NIT). A second attached PDF follows with its name only. A mail with almost no text says "Details are in the attached file".
5. A mail without an attached PDF: its PDF print (the same Gmail-style print as for enquiries) goes with the caption.
   An Excel sheet, or a PDF too big for the queue (over about 15 MB), is named in the caption with its Drive link.
6. The group line is commented in config.toml (paused) until it is switched on. Reading the NIT from a scanned PDF is the next planned step.

### 5. Puja's sent mails to the POST API

```mermaid
flowchart TD
    A1["Step 1: every 2 minutes, look at new mails in Puja's Sent folder"] --> A2{"Step 2: was it sent to laserentry<br/>or enquiry@?"}
    A2 -->|"no"| A0["Leave it"]
    A2 -->|"yes"| A3["Step 3: save it as send_armouring"]
    A3 --> A4["Step 4: send it once to the POST API, with its files.<br/>Send and forget: never sent twice"]
```

1. New mails in Puja's Sent folder that went to laserentry or enquiry@ are saved.
2. Each one is sent once to the POST API, with its files, and noted so it is never sent again.

### 6. Tender clarification mails (sales@ Inbox)

```mermaid
flowchart TD
    C1["Step 1: every 2 minutes, look at new mails in sales@'s Inbox"] --> C2{"Step 2: does the subject say Clarification<br/>or Required document?"}
    C2 -->|"no"| C0["Leave it"]
    C2 -->|"yes"| C3["Step 3: save it as tender_clarification"]
    C3 --> CC{"Step 3b: the LLM reads the mail:<br/>is it really a tender clarification?"}
    CC -->|"no"| C9["No WhatsApp (status not_told)"]
    CC -->|"yes"| C4["Step 4: one WhatsApp message to the group,<br/>with the sender, date and subject"]
```

1. New mails in sales@'s Inbox are checked by subject: Clarification or Required document.
2. A match is saved. The LLM reads it, and only a real tender clarification gets one WhatsApp message to the group (an invoice or GST "clarification" does not).

### 7. Every 2 minutes, in this order

```mermaid
flowchart LR
    O1["1. Look at every mailbox<br/>and save the new mails"] --> O2["2. Read the replies on party questions,<br/>send the questions due"]
    O2 --> O3["3. Read the new enquiries<br/>and work out their rows"]
    O3 --> O4["4. Enter the rows in Smartsheet,<br/>copy the Utility every 30 min"]
    O4 -->|"wait 2 minutes"| O1
```

1. Every mailbox is looked at, one after the other, and the new mails are saved. A problem with one mailbox does not stop the others.
2. Replies on party questions are read, and the questions that are due are sent.
3. The new enquiries are read and their rows worked out.
4. The ready rows go into Smartsheet; every 30 minutes the Utility is copied to the item rows.

### 8. The status of an enquiry

```mermaid
flowchart LR
    W["waiting:<br/>ready for the form"] --> F["submitted:<br/>form sent"]
    F --> R["row:<br/>row found, Docket No"]
    R --> I["items:<br/>items added"]
    I --> D1["written"]
    D1 --> D2["done:<br/>Utility copied"]
    K["ask_party:<br/>party not in our list"] --> K2["party_asked:<br/>question sent"]
    K2 -->|"reply names the party"| W
    U["duplicate:<br/>same enquiry again, never entered"]
    F -->|"form refused, or row not found"| X["refused:<br/>left for a person"]
    W -->|"Reference No already there"| X
```

An enquiry with no status was never put in line: not an enquiry, held for a person, or read before writing was switched on.

## Mailboxes and deploy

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

## The log

The log holds only what was done: a saved mail, a mail sent to the API, a WhatsApp message, a register row, and errors. A check that saves nothing prints nothing; mails from senders off the list, or already saved, are not logged.

```
[12-15 10:53] laserentry.one@gmail.com [Gmail]/Trash: 1 mail(s) saved
    12-15 10:51  saved as mail 317: sales.person@example.com | Fwd: Enquiry of cable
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
  - *The tender team's dockets* (flow 3b): a mail whose subject starts with "Create a docket for <authority> | tender No. …" gets a Laser Tender row without an item list.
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

## Code map

Which part of the code does which step, for whoever changes it.

| Part | What it does |
|---|---|
| **Shared by every mailbox** | |
| `src/main.rs` | Start-up and the loop: one cycle every `poll_seconds`, the steps in the order shown below. |
| `src/config.rs` | Reads `config.toml`: mailboxes with their `flow`, senders, categories, sheet ids, LLM settings, the party questions. |
| `src/fetch.rs` | Opens each folder read-only and finds the mails that arrived since the last check. Saves the ones from listed senders, and colleagues' replies to a party question. |
| `src/db.rs`, `schema.sql` | The tables: `emails` (one row per saved mail, with its proposed row and `write_state`), `attachments`, `folder_state` (how far each folder was read), `relayed` (one note per Laser Power mail given to the POST API). |
| `src/drive.rs` | Puts each file, and a sales mail's PDF print, on Google Drive. The database keeps the link. |
| `src/google.rs` | The Google sign-in (OAuth) of Drive and of a mailbox with `token_env`: a fresh one-hour access token from the token in `.env`. |
| `mail-login.ps1` | Run by hand: signs a mailbox in with Google and writes its token in `.env` (section 1). |
| `src/text.rs` | Takes the text out of PDF and Excel attachments and cuts it into parts. |
| **`src/gmail/`: sales enquiries** | The work on the mails of the `flow = "gmail"` mailboxes. |
| `src/gmail/rules.rs` | Reads the mail by fixed rules: customer, date, subject, party, type, contact, item table, and a colleague's "entry in smartsheet" request. |
| `src/gmail/analyse.rs` | Runs the rules for every waiting mail, asks the LLM only for what is still missing, and decides WRITE or HOLD. |
| `src/gmail/repeat.rs` | The same enquiry again (another forward, sent twice) or a correction: by rule, else by the LLM. |
| `src/gmail/party.rs` | A missing party: the question by SMTP on the mail's thread, and reading the replies on that trail. |
| `src/gmail/sheet.rs` | Reads the register from Smartsheet and builds the row as the entry form would send it. |
| `src/gmail/write.rs` | Puts WRITE rows in: the register row through the form filler, the item rows by the API, then the Utility backfill. |
| `src/gmail/print.rs` | The mail as a PDF in Gmail's print layout, sent with the form. |
| `src/gmail/feed.rs` | The GTP feed: a small read-only web API, behind a key. It also serves the tables page, on the same port. |
| `src/ui.rs`, `src/ui.html` | The tables page (section 5): read-only, no login. |
| `form/` | The form filler: enters register rows through the Sales Enquiry 3 form with a browser ("Write through the form"). |
| **`src/laserpower/`: the Laser Power mailboxes** | The work on the `flow = "laserpower"` mailboxes. Inbox mails whose subject fits a category are saved, and told on WhatsApp when the category says so. Mails in Sent that went to the `sent_to` addresses are saved and each is given to the POST API (section 9). |
| `compare.ps1` | Run by hand: matches the proposed rows with the rows people made. |
