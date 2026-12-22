# Hildebrand Glow (Glowmarkt)

Brings UK smart meter electricity (and gas, where the account has it) into Irori through
Hildebrand Glow's Glowmarkt cloud API (`api.glowmarkt.com`), using DCC data with no extra
hardware.

## Setup

1. Create an account in Hildebrand's **Bright** app and link your UK smart meter (DCC).
2. In Irori, open **Settings → Extensions → Hildebrand Glow** and enter your Bright username
   and password.
3. Add the discovered smart meter device to your home.

## What you get

- **Electricity** (`kWh`, `energy`, `total_increasing`) — today's electricity consumption and
  hourly consumption history.
- **Gas** (`kWh`, `energy`, `total_increasing`) — today's gas consumption and hourly
  consumption history, when the account has a gas meter.

## Late-arriving readings

UK DCC smart meter readings commonly arrive 30 minutes to several hours late. Each poll fetches
a 48-hour lookback window of hourly readings (`PT1H`) and records every reading at the hour it
belongs to rather than when it arrived. Earlier partial hours are updated in place once the
complete reading arrives.

## Privacy and rate limits

- Your username and password stay in `secrets.toml` (the password is `writeOnly` and never sent
  back to the UI). The session token is cached in private extension storage across restarts.
- Polling defaults to every 30 minutes within a configurable daily call budget (default 240
  calls/day), respects `Retry-After` on HTTP 429, backs off exponentially on server or network
  errors, and re-authenticates automatically on HTTP 401.
