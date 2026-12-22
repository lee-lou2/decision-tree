# Security

Report vulnerabilities privately to **lee@lou2.kr**. Do not open a public issue for
secrets, auth bypasses, or key handling. Include the affected commit, a reproduction,
and the impact.

## How secrets are stored

- Login passwords: Argon2id (`v2:`, PHC string with its own random salt). Hashes written
  before 0.9 were salted SHA-256 (`v1:`); they still verify and are replaced at the next login.
  Five wrong passwords in a row start a backoff (1 s doubling to 60 s).
- Decision API keys and LLM tokens: AES-256-GCM at rest. The key material lives **outside**
  the database (`DECISION_TREE_SECRET_KEY_FILE`, `DECISION_TREE_SECRET_KEY`, or a `0600` sibling
  `.decision-tree.key`), so a database dump alone is not enough.
- Session tokens and integration API keys: SHA-256 hashes only. An API key reaches the data
  endpoints; settings, key management and the seed reset need a login session.

Never commit `.env`, `.decision-tree.key`, `.decision-tree.salt`, or `data/*.db`.

## What the log holds

Every finished search and ingest writes one `run` line at `info`: where it landed, scores,
timings, and the first 200 characters of the request. That text is what makes it possible
to measure the server against the requests it really gets; it is also whatever your users
typed. Set `DECISION_TREE_LOG_QUERIES=0` to leave the text out, and treat the log file like the
database. Secrets are never logged: settings changes log names and ids only.

## Before exposing the server

The default bind is `127.0.0.1`. Without a login password the process runs in open mode, where
an unauthenticated caller can claim the password, reset the seed, and read settings.
Set a password before changing `DECISION_TREE_BIND`. See
[`AGENTS.md`](AGENTS.md#deployment-safety) for the current deployment caveats.
