# Pantry

A Telegram bot that orders groceries from Zepto, from a voice note or text like *"bread aur do anda"*.
Using it: [www.vaari.dev/pantry](https://www.vaari.dev/pantry/), built from `site/` by
`python3 site/build.py`, which fails if the site disagrees with the code.

```
Telegram ⇄ bot ─ Gemini: voice → text, text → items, basket edits, settings, and fast decisions
               └ Zepto's MCP server: search, cart, bill, order
```

Each order is recorded before it is placed and confirmed in Zepto's history, so an interrupted
order is reported, never retried.

## Deploy

GitHub environment `oracle-cloud` (`main` branch only): variables `TELEGRAM_ADMIN_ID`, `SSH_HOST`,
`SSH_USER`, `SSH_KNOWN_HOSTS`, optional `DEPLOY_DIR`; secrets `TELEGRAM_BOT_TOKEN`,
`SSH_PRIVATE_KEY`, `GEMINI_API_KEY`. A push to `main` deploys; a new bot token makes the old bot
point everyone to the new one first. *Actions → Operate* runs `check` (`oracle-cloud`) or `remove`
(separate `oracle-cloud-destructive` environment with required reviewers and SSH settings).

Logs: Loki, `{service_name="pantry"}`; never message text.

## Develop

```sh
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked && python3 -m unittest discover -s site -p 'test_*.py'
```
