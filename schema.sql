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
    raw        BYTEA NOT NULL,         -- the full original mail, attachments included
    raw_hash   BYTEA GENERATED ALWAYS AS (sha256(raw)) STORED,
    status     TEXT NOT NULL DEFAULT 'pending',  -- the analysis step picks up 'pending' rows; 'saved' = a Laser Power mail, only kept
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- the same mail seen in Inbox and later in Trash is saved once
    UNIQUE (mailbox, raw_hash)
);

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
    ADD COLUMN IF NOT EXISTS model          TEXT;   -- the model that answered

CREATE INDEX IF NOT EXISTS emails_thread ON emails (mailbox, thread_id);

CREATE TABLE IF NOT EXISTS attachments (
    id           BIGSERIAL PRIMARY KEY,
    email_id     BIGINT NOT NULL REFERENCES emails (id) ON DELETE CASCADE,
    filename     TEXT,
    content_type TEXT,
    is_inline    BOOLEAN NOT NULL,     -- shown inside the body, e.g. a logo in the signature
    data         BYTEA NOT NULL,
    size_bytes   INT GENERATED ALWAYS AS (octet_length(data)) STORED
);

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
