# Running daytrader on a server

The service (`daytrader serve`) runs the daily manager at 4:25pm ET, watches for fills,
sends push alerts, and serves the dashboard. Docker Compose runs it next to Caddy, which
gets an HTTPS certificate automatically. The bot itself is never exposed directly.

## What you need

- A small Linux server (1 vCPU / 1 GB is plenty) with Docker and the compose plugin.
- A domain name (or subdomain) whose DNS A/AAAA record points at the server.
- Ports 80 and 443 open (Caddy needs 80 to get the certificate).

## First deploy

```bash
# on your computer: copy the project, without build output or local data
rsync -av --exclude target --exclude data --exclude logs --exclude reports --exclude results \
      --exclude .env ./ user@server:~/daytrader/

# copy secrets separately, then lock them down on the server
scp .env user@server:~/daytrader/.env
ssh user@server 'chmod 600 ~/daytrader/.env'
```

On the server, in `~/daytrader/.env`, set at least:

| Variable | What |
|---|---|
| `ALPACA_API_KEY`, `ALPACA_API_SECRET` | Paper keys (the service never trades live unless you change the command). |
| `DASHBOARD_PASSWORD` | 12+ characters. `openssl rand -base64 24` makes a good one. |
| `DOMAIN` | e.g. `trader.example.com` |
| `FEATURES` | `push` to build in phone notifications; blank to leave them out. |
| `NTFY_TOPIC` | With `FEATURES=push`: a long random topic, e.g. `daytrader-$(openssl rand -hex 12)`. |

Then:

```bash
cd ~/daytrader
mkdir -p data reports logs && sudo chown -R 10001 data reports logs   # the container's user
docker compose up -d --build
docker compose logs -f daytrader
```

Open `https://<DOMAIN>` and sign in. With push built in, press **Send a test** under Settings.

## Phone alerts

Push notifications are a build option: set `FEATURES=push` in `.env` and rebuild
(`docker compose up -d --build`). Without it the image has no ntfy code at all; alerts still
show under Activity on the dashboard. Settings shows whether push is built in and configured.

1. Install **ntfy** (Android: Play Store / F-Droid; iPhone: App Store).
2. Subscribe to your `NTFY_TOPIC` (server `https://ntfy.sh`, or your own).
3. Press **Send a test** under Settings on the dashboard, or run
   `docker compose exec daytrader daytrader notify-test`.

On ntfy.sh, anyone who knows a topic name can read it, so keep the topic long and random.
For full privacy self-host ntfy and set `NTFY_URL` (and `NTFY_TOKEN` if it requires login).
Choose which events push under `[notify]` in `config/settings.toml`.

Add the dashboard to your phone's home screen to use it like an app.

## Day to day

| Task | Command |
|---|---|
| Logs | `docker compose logs -f daytrader` |
| Restart after editing `config/settings.toml` | `docker compose restart daytrader` |
| Update after code changes | rsync again, then `docker compose up -d --build` |
| Kill switch from the shell | `docker compose exec daytrader daytrader halt` (add `--flatten` to sell) |
| Back up | copy `data/` (alert history, schedule state) and `.env` |

## Security notes

- The dashboard requires the password; it refuses to start on a public address without one.
- Sessions are HttpOnly, SameSite=Strict, Secure cookies; actions need htmx's request header
  (blocks cross-site forms); only `https://<DOMAIN>` is accepted as Host; 10 failed logins
  lock sign-in for 15 minutes.
- Keep the server patched, use SSH keys, and consider a firewall allowing only 22/80/443.
- The service trades paper money. Real money still needs `TRADING_MODE=live` *and* changing
  the container command to `daytrader serve --live --yes-real-money`.
