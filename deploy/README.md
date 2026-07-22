# Deploying IronClaw

Map of every supported install path. Pick one.

## 1. Installers (easiest — once releases are published)

> **Status:** no GitHub Release has been cut for this fork yet, so the installer
> URLs below currently 404. Until the first release is published, use **path 2
> (build from source)** — it is the working path today. Once releases exist, the
> commands below become the easiest option.

Prebuilt binaries and installers are (will be) published on
[GitHub Releases](https://github.com/tmartin2113/ironclaw/releases):

- **macOS / Linux / WSL:** `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/tmartin2113/ironclaw/releases/latest/download/ironclaw-installer.sh | sh`
- **Windows (PowerShell):** `irm https://github.com/tmartin2113/ironclaw/releases/latest/download/ironclaw-installer.ps1 | iex`
- **Windows (MSI):** download `ironclaw-x86_64-pc-windows-msvc.msi` from the Releases page and run it.

Then run `ironclaw` — first run launches the onboarding wizard.

## 2. Bare binary on a single machine (systemd / launchd)

For non-interactive setups (servers, provisioning scripts) where you don't
want the wizard:

1. Install the binary (path 1 above, or `cargo build --release`).
2. `mkdir -p ~/.ironclaw && cp deploy/local.env.example ~/.ironclaw/.env`, then edit it
   (profile, LLM credential, gateway token — see the comments in that file).
3. Run `ironclaw` in the foreground to verify, then daemonize with the built-in
   service manager: `ironclaw service install` (systemd user unit on Linux,
   launchd agent on macOS). Also available: `ironclaw service start|stop|status|uninstall`.

## 3. Self-hosted Docker Compose

Runs IronClaw plus its dependencies as containers, using the published images
(`ghcr.io/tmartin2113/*`):

1. Copy `deploy/selfhost.env.example` to `selfhost.env` and fill it in.
2. `docker compose -f docker-compose.selfhost.yml up -d`

See the comments in `docker-compose.selfhost.yml` and
`deploy/selfhost.env.example` for the service layout and required variables.

## 4. Legacy: GCP Compute Engine (the other files in this directory)

`setup.sh`, `ironclaw.service`, `cloud-sql-proxy.service`, and `env.example`
are the **GCP-specific** path: a Debian VM running the Docker image with
Cloud SQL (via the Cloud SQL Auth Proxy) and Artifact Registry. They are not
the generic install path — use paths 1–3 unless you are deploying to GCP
Compute Engine. Entry point: `sudo bash setup.sh` on a fresh VM (see the
header comments in that script for prerequisites).

## Shell completions

Pre-generated scripts ship at the repo root (`ironclaw.bash`, `ironclaw.zsh`,
`ironclaw.fish`); regenerate any of them with `ironclaw completion --shell <bash|zsh|fish>`.
Install:

- **bash:** `ironclaw completion --shell bash > ~/.local/share/bash-completion/completions/ironclaw`
- **zsh:** `ironclaw completion --shell zsh > ~/.zfunc/_ironclaw` (with `~/.zfunc` in your `fpath` before `compinit`)
- **fish:** `ironclaw completion --shell fish > ~/.config/fish/completions/ironclaw.fish`
