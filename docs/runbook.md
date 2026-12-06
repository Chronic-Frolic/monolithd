# Monolith Event Controller runbook

## Current phase: observe-only suspend policy

`monolith_suspend_status.py` is deliberately read-only. It identifies the active
physical `seat0` session, reports its idle status and duration, lists systemd
inhibitors, and explains why automatic suspend is not yet eligible.

It must not call `systemctl suspend`, create an inhibitor, change RGB, or expose
a network endpoint in this phase.

## Intended suspend rule

Automatic suspension becomes eligible only when all conditions are true:

1. The active physical `seat0` session has been idle for the configured timeout.
2. No workload holds a blocking `sleep` inhibitor.
3. No manual remote suspend block is active.
4. No gaming or streaming safeguard is active.
5. The wake/start grace period has elapsed.

Do not use global `logind` `IdleAction` for this appliance: persistent SSH and
user-manager sessions make its all-sessions idle requirement unsuitable.

## Future controls

The manual remote block will be a named, systemd-managed `sleep` inhibitor with
an explicit reason and expiry. It will be added through the existing narrow
Monolith Remote allow-list only after this observer has been validated.

## Manual remote suspend block

`monolith-suspend-block.service` is a non-enabled user service. When started, it
holds a named blocking `sleep` inhibitor through `systemd-inhibit`; `RuntimeMaxSec=12h`
releases the block automatically. Stopping the unit releases it immediately.

Monolith Remote exposes authenticated `POST /suspend-block` and
`POST /suspend-unblock` actions. `GET /status` reports whether the block is active
and its remaining lifetime. This is a manual safety control only; it does not enable
automatic suspension.

## Agent work and ssh logins (2026-11-24)

The sleep policy counts two more momentary activities, each restarting the quiet clock
(`src/sleep_policy.rs`, sources `ssh` and `agents`):

- **ssh logins:** sshd's `Accepted` lines in the system journal (`SYSLOG_IDENTIFIER=sshd-session`
  or `sshd`), polled every 10 s. Agents on the laptop run one-shot ssh commands that last about
  a second, so open sessions are not polled; only logins count, and an ssh terminal left open
  does not hold the machine awake.
- **Agent work on this machine:** a Claude Code hook in `~/.claude/settings.json` on White
  Monolith (not synced; backups beside it as `settings.json.bak-*`) touches
  `$XDG_RUNTIME_DIR/monolith-events/agent-activity` on `UserPromptSubmit`, `PreToolUse` and
  `Stop`. An idle Remote Control server runs no hooks, so it never counts. Every entry runs:

      touch "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/monolith-events/agent-activity" 2>/dev/null || true

  A session reads its hooks when it starts, so sessions already open before the hook was
  added don't touch the marker.

Each source reads active for five minutes after its latest event, so the journal shows
`ssh: active (login from …)` / `agents: active (working)` and `idle` once per burst. One tool
call longer than the quiet period (one hour since 2026-11-29) is not covered: hold a block around it,
`systemd-inhibit --what=sleep --mode=block --who=agent --why="<task>" <command>`.

## Jellyfin playback (2026-12-05)

The sleep policy's `jellyfin` source (`src/jellyfin.rs`) asks Jellyfin's `/Sessions` on
`127.0.0.1:18451` every 10 s, in its own task, each poll capped at 3 s. A session with a
`NowPlayingItem` that is not paused counts as activity. A pause reads idle, so the quiet clock
restarts at the pause and a paused film gets one quiet period before the suspend.

- **Key:** the Jellyfin API key named `monolithd` (Dashboard → API Keys; created by
  server-config's `jellyfin-setup.py`) in `~/.config/monolith/jellyfin.env` as
  `JELLYFIN_API_KEY=…`, mode 0600, outside Git. Jellyfin 12.2 takes it only in
  `Authorization: MediaBrowser Token="…"`; `X-Emby-Token` gets 401.
- **Readings:** nothing listening on the port reads idle (Jellyfin is down, so nobody can
  watch). No key, HTTP 401, a timeout or unexpected JSON reads unknown, which holds the
  machine awake until fixed; the reason is in the journal and in `sleep-policy.json`.
- **A client that vanishes mid-film** (TV switched off) stops reporting progress. Jellyfin ends
  such a playback by itself: its `SessionManager.CheckForIdlePlayback` runs every 5 min and
  stops any playback with no check-in for more than 5 min, so the worst case is about 10 min,
  plus this source's 10 s poll. Measured 2026-12-05: a client that reported Playing at
  19:37:07 and then nothing was dropped between 19:44:47 and 19:44:56 (about 7¾ min), and
  the policy logged `jellyfin: idle` at 19:44:56. Jellyfin never ends a paused session here
  (`InactiveSessionThreshold` 0), but paused already reads idle.
- **Check:** `jq .sources.jellyfin "$XDG_RUNTIME_DIR/monolith-events/sleep-policy.json"`, or
  `journalctl --user -u monolith-sleep-policy | grep jellyfin:`. server-config's
  `media-e2e.py sleep-hold` fakes a playing client through Jellyfin's playback reporting API
  (an API-key session shows in `/Sessions` like a real one) and checks active, then paused
  and idle with the clock restarted at the pause (3/3 on 2026-12-05).

## qBittorrent downloads (2026-12-06)

`monolith-reporters` follows qBittorrent (`src/qbittorrent.rs`): every 5 s it reads
`/api/v2/torrents/info?filter=downloading` on `127.0.0.1:18446`, plus the job's own torrents
by hash once they leave that list, so it can tell finished from stopped or removed. A
download is a controller job, so it holds the watchdog's sleep block like any other job.

- **Owner decision 2026-12-06: stalled and queued downloads never hold the machine.** Only
  data arriving (`downloading`, `forcedDL`, metadata at a rate above zero) starts and holds a
  job. Disk work on a download (`moving` out of the temp folder, `checkingDL`, `allocating`)
  keeps a running job but never starts one. When nothing in a job has received data for
  60 s, the job fails "no data arriving: N downloads stalled or queued"; the 60 s rides out
  a swarm's gaps between pieces. The next data starts a new job.
- **Bars:** `per_service` (the default) is one job `qbittorrent:downloads` over every
  unfinished download, in MiB, keeping the ones that finish while it runs, so the bar
  never moves backwards. `qbittorrent = "per_item"` under `[bars.services]` in
  `config/reporters.toml` gives each receiving torrent its own job `qbittorrent:<hash>`.
- **Endings:** complete when every torrent in the job has finished; a torrent stopped by
  hand, in error, missing its files or removed leaves the job, and a job left empty fails
  with that reason. qBittorrent not running (connection refused) fails its jobs with no
  warning. Any other failure for 60 s (login refused, HTTP error, unexpected JSON, timeout)
  raises warning `qbittorrent:blind` and fails the jobs; the next good read clears it.
- **Login:** the WebUI account in `~/.config/monolith/qbittorrent.env` (`QBT_USER`,
  `QBT_PASS`, mode 0600, outside Git), never logged. qBittorrent 5.2 keeps connections
  open and sizes replies with `Content-Length`, and its host-header check and session
  cookie (`QBT_SID_8446`) follow the public port: requests say `Host: localhost:8446` with a
  matching `Referer`. With `Host: 127.0.0.1:18446` the session is refused (probed
  2026-12-06).
- **Check:** `monolithd event status` lists `qbittorrent:` jobs;
  `journalctl --user -u monolith-reporters | grep qbittorrent` has announcements, endings
  and read failures; `jq .sources.jobs "$XDG_RUNTIME_DIR/monolith-events/sleep-policy.json"`
  shows the hold. server-config's `media-e2e.py download-hold` adds a small public-domain
  torrent and checks the job, the sleep hold and the completion, then removes it.

## OpenRGB SDK baseline

`openrgb-sdk.service` runs the existing OpenRGB AppImage as a rootless, loopback-only
SDK server on `127.0.0.1:6742`. It is enabled for the user default target and must
not be exposed through Tailscale Serve or any other network ingress.

The isolated Python environment is `~/.local/share/monolith-events/venv`; it is not
tracked in Git. The Gamescope game observer it served was retired on 2026-09-25.

## SDK diagnostics

The Python SDK probe and wiring diagnostics (`rgb_sdk_probe.py`, `rgb_sdk_diagnostic.py`)
and the OpenRGB profiles were retired on 2026-09-25; recover them from Git history if
needed. For header LED mapping use `tools/probe-header.sh`.
