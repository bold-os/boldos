# The dashboard HTTP API

An agent should use the `boldos` CLI (`boldos --json`). This page describes what the dashboard page itself calls.

## Rules

- Host must be `localhost:8480` or `127.0.0.1:8480`. Any other Host gets 421.
- Every `POST` needs an `Origin` equal to `http://` plus that host, and `Content-Type: application/json`.
- A session goes in `Authorization: Bearer <token>`. There are no cookies and no CORS headers.
- One request per connection. Bodies are at most 64 KiB. `Transfer-Encoding` is refused.

## Endpoints

- `POST /api/claim` with `{"token":"<64 hex>"}`: spends a one-time link and answers `{"session":"<64 hex>"}`.
- `POST /api/login` with `{"passphrase":"..."}`: helperd checks the approval passphrase and the dashboard opens a session.
- `POST /api/call` with `{"verb":"status","args":{}}`: calls one helper verb and answers `{"v":1,"id","exit","envelope"}`. Optional `plan`, and `passphrase` for a call that needs approval (exit 3).
- `POST /api/logout`: ends the session.

Verb arguments are ids, enums and numbers only, checked against the verb table before the call. A verb that is in the table but not built yet answers exit 70.

## Untrusted text

Text from apps, logs and the catalogue is untrusted. The page shows it as text, never as HTML.
