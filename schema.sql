CREATE TABLE IF NOT EXISTS emails (
    id         BIGSERIAL PRIMARY KEY,
    mailbox    TEXT NOT NULL,          -- the email id the mail came to
    folder     TEXT NOT NULL,          -- where it was first seen (INBOX or the Trash folder)
    message_id TEXT,
    sender     TEXT NOT NULL,
    subject    TEXT,
    sent_at    TIMESTAMPTZ,
    body_text  TEXT,
    body_html  TEXT,
    raw        BYTEA NOT NULL,         -- the original mail; from 29 Dec 2026 without the bodies of its files (on Drive)
    raw_hash   BYTEA,                  -- sha256 of the mail as received, before its files were taken out
    status     TEXT NOT NULL DEFAULT 'pending',  -- the analysis step picks up 'pending' rows; 'saved' = a Laser Power mail, only kept
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- the same mail seen in Inbox and later in Trash is saved once
    UNIQUE (mailbox, raw_hash)
);

-- raw_hash was worked out from raw; raw now loses its files after saving, so the hash of the mail as received is kept.
ALTER TABLE emails ALTER COLUMN raw_hash DROP EXPRESSION IF EXISTS;

-- Added after the first version; written as ALTER so an existing table gets them too.
ALTER TABLE emails
    ADD COLUMN IF NOT EXISTS thread_id      TEXT,   -- Gmail's thread id (hex, as the Gmail API shows it); same for a mail and its replies
    ADD COLUMN IF NOT EXISTS in_reply_to    TEXT,   -- empty = new conversation, filled = a reply
    ADD COLUMN IF NOT EXISTS category       TEXT,   -- chosen by the analysis step; for a Laser Power mail: its category from config.toml, or 'send_armouring'
    ADD COLUMN IF NOT EXISTS analysis       JSONB,  -- full answer of the analysis step
    ADD COLUMN IF NOT EXISTS analysed_at    TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS attempts       INT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS error          TEXT,   -- why the last analysis try failed
    ADD COLUMN IF NOT EXISTS files_not_read TEXT[], -- attachments the analysis could not read
    ADD COLUMN IF NOT EXISTS entry_proposed JSONB,  -- the sales register row and item rows this mail would become
    ADD COLUMN IF NOT EXISTS usage          JSONB,  -- tokens the LLM call used, as the API reports them; empty when a rule made the answer
    ADD COLUMN IF NOT EXISTS model          TEXT,   -- the model that answered
    ADD COLUMN IF NOT EXISTS notified_at    TIMESTAMPTZ, -- a Laser Power mail: when its WhatsApp message was put on the queue; empty = not told
    -- The write step (src/gmail/write.rs). Empty = never to be written (HOLD, a dry-run row, or analysed before writing was on).
    -- 'waiting' -> 'row' (register row in) -> 'items' (item rows in) -> 'written' (files on the row); 'refused' = left for a person.
    ADD COLUMN IF NOT EXISTS write_state    TEXT,
    ADD COLUMN IF NOT EXISTS docket_no      TEXT,   -- the register's own number of the row, e.g. ENQ-22547-25-26
    ADD COLUMN IF NOT EXISTS sheet_row_id   BIGINT, -- Smartsheet's id of that register row
    ADD COLUMN IF NOT EXISTS write_note     TEXT,   -- why it was refused, or which file could not be attached
    -- Also 'duplicate' (the same enquiry as mail `same_as`, never written), and for a party not in the list (src/gmail/party.rs):
    -- 'ask_party' (the forwarder is to be asked) -> 'party_asked' (asked; waits for the reply) -> 'waiting' once the reply names it.
    -- A "Create a docket" request whose sender replies "do not create": 'refused' if not written yet, else 'cancel' -> 'cancelled' (register row deleted).
    ADD COLUMN IF NOT EXISTS same_as        BIGINT, -- the earlier mail this one repeats ('duplicate') or corrects
    ADD COLUMN IF NOT EXISTS party_asked_id TEXT,   -- Message-ID of the engine's question about the party, without < >
    ADD COLUMN IF NOT EXISTS party_asked_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS answer_to      BIGINT; -- a reply to that question (status 'answer'): the mail it answers

CREATE INDEX IF NOT EXISTS emails_thread ON emails (mailbox, thread_id);

-- When the sender of a written mail got the reply with its Docket No (party.rs): until 30 Dec 2026 only a "Create a
-- docket for" mail, since then every written enquiry. Added once: the dockets made before the reply existed are
-- marked told then, so they get no late mail.
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns
                   WHERE table_schema = current_schema() AND table_name = 'emails' AND column_name = 'docket_told_at') THEN
        ALTER TABLE emails ADD COLUMN docket_told_at TIMESTAMPTZ;
        UPDATE emails SET docket_told_at = now() WHERE docket_no IS NOT NULL;
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS attachments (
    id           BIGSERIAL PRIMARY KEY,
    email_id     BIGINT NOT NULL REFERENCES emails (id) ON DELETE CASCADE,
    filename     TEXT,
    content_type TEXT,
    is_inline    BOOLEAN NOT NULL,     -- shown inside the body, e.g. a logo in the signature
    data         BYTEA,                -- the file itself; empty when it is on Drive (drive_link) or a logo left out
    size_bytes   INT
);

-- With [drive] the file goes to Google Drive and only its link is kept. size_bytes was worked out from data at first.
ALTER TABLE attachments
    ALTER COLUMN data DROP NOT NULL,
    ALTER COLUMN size_bytes DROP EXPRESSION IF EXISTS,
    ADD COLUMN IF NOT EXISTS kind          TEXT NOT NULL DEFAULT 'file', -- 'file' (from the mail) or 'print' (the mail as a PDF)
    ADD COLUMN IF NOT EXISTS drive_file_id TEXT,
    ADD COLUMN IF NOT EXISTS drive_link    TEXT;  -- opens the file in Drive (anyone with the link can view)

CREATE INDEX IF NOT EXISTS attachments_email ON attachments (email_id);

CREATE TABLE IF NOT EXISTS folder_state (
    mailbox     TEXT NOT NULL,
    folder      TEXT NOT NULL,
    uidvalidity BIGINT NOT NULL,
    last_uid    BIGINT NOT NULL,       -- highest mail number already checked in this folder
    PRIMARY KEY (mailbox, folder)
);

-- The Laser Power step (src/laserpower): one note per mail of a Sent folder that was given to the POST API.
-- The mail itself is in `emails`, category 'send_armouring'.
CREATE TABLE IF NOT EXISTS relayed (
    mailbox     TEXT NOT NULL,
    folder      TEXT NOT NULL,
    uidvalidity BIGINT NOT NULL,
    uid         BIGINT NOT NULL,            -- the mail's number in that folder
    message_id  TEXT,
    subject     TEXT,
    size_bytes  BIGINT NOT NULL DEFAULT 0,  -- what was downloaded for this mail, for the daily limit
    result      TEXT,                       -- 'sent', or why it was set aside; empty while it still has to be sent
    tries       INT NOT NULL DEFAULT 0,
    at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox, folder, uidvalidity, uid)
);
