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
2. Copy `config.example.toml` to `config.toml`. For each mailbox set the address, `host = "imap.gmail.com"`, the senders to keep, and whether to read Trash. Fill in `[smartsheet]`, or delete that block to only collect mails. Leave `[analysis]` commented out to run without any LLM.

## 3. Test the access

```
docker compose run --rm engine cargo run -- --check
```

Prints one line per mailbox, for example `login OK, Gmail thread ids: yes, Trash folder: [Gmail]/Bin`. It reads and saves nothing.

## 4. Run

| What | Command |
|---|---|
| One cycle, then stop | `docker compose run --rm engine cargo run -- --once` |
| With `[analysis]` on: see what the waiting mails would cost, without calling the LLM | `docker compose run --rm engine cargo run -- --estimate` |
| Keep running (every `poll_seconds`) | `docker compose up -d` |
| Watch what it does | `docker compose logs -f engine` |
| Stop | `docker compose down` |
| Tests | `docker compose run --rm engine cargo test -- --include-ignored` |

`docker-compose.yml` points the engine at the Postgres container it starts. To use another database, change `DATABASE_URL` there.

## 5. Look at the data

```
docker compose exec db psql -U postgres -d email_engine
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

```
.\compare.ps1 -Since 2026-12-02
```

This reads the rows people made in the two sheets since that date, matches them with the saved mails (by Reference No, then by subject and customer email), prints how many values are the same, and writes every row to `compare.csv`. The file holds customer data and is not committed.

## 7. Run on the server (dry run)

The server runs the same engine from an image that GitHub Actions builds (`.github/workflows/deploy.yml`): every push to `main` runs the unit tests, builds `ghcr.io/laser-power-infra/email-auto-engine`, and the server's self-hosted runner pulls it into `D:/email-auto-engine` (`docker-compose.prod.yml`). The heavy build never runs on a developer PC.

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
| Match with what people entered | `.\compare.ps1 -Since 2026-12-15 -DbContainer postgres -DbUser <user>` |
| Stop / start | `docker compose stop email-auto-engine` / `docker compose up -d` |

## How it works

- **Nothing in the mailbox is changed.** Mails are not marked as read, moved or deleted.
- **One row per mail.** A reply is a new row with the same `thread_id` (Gmail's own thread id, in the same form the Gmail API uses). `in_reply_to` is empty for a new conversation.
- **Only listed senders are saved.** Our own replies are not.
- **Status:** `pending` (saved, waiting) → `analysed` (its row is worked out, or it is no enquiry). To work a mail out again: `UPDATE emails SET status = 'pending' WHERE id = …`.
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
