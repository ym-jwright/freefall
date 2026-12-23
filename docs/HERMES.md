# Hermes as a tool: Freefall on your own machines

This page is a generic install. It names no host, LAN address or user. Replace `HOST`, `APP` and `EXE` with values from your network and desktop.

Hermes (the agent) uses Freefall as a computer-use tool. A Linux host runs the Freefall brain. Hermes talks to that brain through Freefall's MCP bridge. A Windows or Linux desktop client stays connected in `--listen` mode so the brain can see the screen and send commands. The same setup works when the brain, Hermes and the desktop share one machine.

## What it is

Three processes, on one machine or two:

```
  Hermes (the agent)
       |
       |  MCP over stdio
       |  tools named mcp__freefall__*
       v
  +------------------+     unix socket      +-------------------------------+
  |  freefall mcp    | <------------------> |  brain host (Linux, Python    |
  |  FREEFALL_PORT=  |  ~/.freefall/        |  3.11+)                       |
  |  8765            |  control-8765.sock   |                               |
  +------------------+                      |  freefall serve               |
                                            |    --host HOST --port 8765    |
                                            |    --runs-dir DIR             |
                                            |                               |
                                            |  planner + decider  ------->  |  model provider
                                            |  (API keys from brain.env)    |  (DeepSeek, ...)
                                            +---------------+---------------+
                                                            |
                                                            |  WebSocket
                                                            |  ws://HOST:8765/v1/session
                                                            |  (plain ws://, no auth)
                                                            v
                                            +-------------------------------+
                                            |  desktop being controlled     |
                                            |  freefall-windows --listen    |
                                            |    --mode background          |
                                            |    --private EXE              |
                                            |    --brain ws://HOST:8765/    |
                                            |           v1/session          |
                                            |    --yes                      |
                                            |  (or freefall-linux)          |
                                            +-------------------------------+
```

- **Brain.** `freefall serve --host HOST --port 8765 --runs-dir DIR` on a host with Python 3.11 or newer. It calls the planner and the decider (the model provider you configured), runs the safety gate, and keeps the MCP control socket at `~/.freefall/control-<port>.sock` (port 8765 by default). `--runs-dir` writes one JSONL timing log per session under `DIR` and turns session logging on for that process.
- **MCP bridge.** `freefall mcp` over stdio. Hermes starts it and sees the tools as `mcp__freefall__*` (the Freefall tool name after the prefix, for example `mcp__freefall__freefall_observe`). Set `FREEFALL_PORT=8765` in the MCP server environment so the bridge finds the brain's control socket. HTTP is optional: set `FREEFALL_MCP_TOKEN` to a random secret and run `freefall mcp --http 127.0.0.1:8766`. HTTP binds to loopback only.
- **Client.** On the desktop being controlled: `freefall-windows --listen --mode background --private <exe> --brain ws://HOST:8765/v1/session --yes`, or the Linux client `freefall-linux` with the same flags. The brain needs exactly one connected client. `--listen` is what keeps that session open for MCP.

The Mac app is a different client. This page is about the headless Windows and Linux binaries.

## Configuration reference

### Brain config (`~/.config/freefall/config.toml`)

Lookup order, later wins: defaults, this file, `./freefall.toml` in the working directory, `FREEFALL_*` environment variables, CLI flags. A `freefall.toml` in the working directory cannot pick the provider or other untrusted keys; the user file can. Keys used by this setup:

| Key | Role |
|---|---|
| `provider` | Planner spec, `vendor:model`. The installer default is `deepseek:deepseek-flash`. `deepseek-v4-pro` cannot read images. |
| `decider` | Decision model for risk and `step_done`. The installer default is `structured:deepseek:deepseek-flash`. |
| `max_tokens` | Planner output budget per turn. The package default is 600. |
| `log_sessions` | When true, `serve` writes one JSONL timing log per client session under `runs_dir`. Passing `--runs-dir` on `serve` also turns this on for that process. |

Other keys (`runs_dir`, `stt`, `max_turns`, ...) are in the package; this setup only needs the four above plus the command-line `--runs-dir`.

The brain does **not** load `brain.env` by itself. The systemd unit uses `EnvironmentFile=`. A brain started by hand needs the keys already in its environment (`set -a; . ~/.config/freefall/brain.env; set +a`).

### Env file for provider API keys

Keep keys in a file such as `~/.config/freefall/brain.env`, mode `0600`. The file names variables; it is not a Freefall config. Typical lines:

```
DEEPSEEK_API_KEY=
```

Set only the keys your `provider` and `decider` need (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `DEEPSEEK_API_KEY`, ...). Config files never store key values. Never commit this file. The installer creates it with mode `0600` and never prints key values.

### Ports, `--runs-dir`, and MCP environment

| Name | Default | Meaning |
|---|---|---|
| Session WebSocket | 8765 | `ws://HOST:8765/v1/session`. Clients connect here. |
| MCP HTTP (optional) | 8766 | `freefall mcp --http 127.0.0.1:8766`. Needs `FREEFALL_MCP_TOKEN`. |
| `--runs-dir DIR` | (off) | Write session logs here. The installer default is `~/freefall/runs`. |
| `FREEFALL_PORT` | 8765 | MCP bridge: which brain control socket to open (`~/.freefall/control-<port>.sock`). Must match `serve --port`. |
| `FREEFALL_MCP_TOKEN` | unset | Required for MCP HTTP: 32+ printable ASCII characters, no spaces. Send `Authorization: Bearer <token>` on every request. |

### systemd user unit

`scripts/install-hermes.sh` writes a **user** unit on the host it runs on (`~/.config/systemd/user/freefall-brain.service`). Without `--systemd` it only writes the unit. With `--systemd` it also enables and starts it (`systemctl --user`). The unit loads `brain.env`, sets `FREEFALL_PORT`, and runs `freefall serve` with the host, port and runs directory you chose. It does not embed key values. For a user unit to start at boot without a login, enable lingering for that user (`loginctl enable-linger`). Check the unit with `systemctl --user status freefall-brain` and `journalctl --user -u freefall-brain`.

A user unit cannot bind a privileged port; 8765 is fine.

### The modes the headless client accepts

| Mode | What it does |
|---|---|
| `dry-run` | Default. Plans and reports; posts no input. |
| `background` | Acts only on the app bound with `--private`. The pointer stays put. Required for Hermes to click and type in one app. |
| `guide` | Explains, points and draws. The client refuses acting commands. |
| `drive` | Real pointer and keyboard, after `--drive-consent`. Whole screen unless `--private APP` is given. Esc twice takes control (session stays connected, capture pauses, commands are refused); Esc twice again disconnects. Headless confirmations are denied unless the Windows `--ui` pill is on, so gated sends, deletes and payments are refused without it. |

Drive is available from the headless clients with `--mode drive --drive-consent`. `--drive-consent` is a real acceptance, like `--yes`: it is the user's explicit permission for Freefall to move the real mouse and type real keys. `--private` stays optional; full screen is the default scope. Test drive mode live on Windows before relying on it: the drive fixes in the client are built and tested with fakes and have not yet been verified on a real Windows desktop (the NOTE in `clients/core/src/runner.rs`). Switch mode while idle with MCP `freefall_set_mode`.

## Generic install: Linux brain host

From a checkout of this repository, on the machine that will run the brain:

```bash
scripts/install-hermes.sh --help
scripts/install-hermes.sh --dry-run
scripts/install-hermes.sh
```

Defaults: listen on `127.0.0.1:8765`, runs in `~/freefall/runs`, provider `deepseek:deepseek-flash`, decider `structured:deepseek:deepseek-flash`, env file `~/.config/freefall/brain.env`. For a desktop on another machine on a trusted LAN, bind all interfaces (or the LAN address) and point the client at this host:

```bash
scripts/install-hermes.sh --host 0.0.0.0 --port 8765 --systemd
```

The installer is idempotent. It creates `.venv` in the checkout and installs the package with pinned dependencies, the same way `scripts/install.sh` installs the brain (`uv` or `python3 -m venv`, then `uv pip install -e` or `pip install -e`). It does not start a model call and does not need an API key to finish. It never overwrites an existing `config.toml` or `brain.env` unless you pass `--force`. `--dry-run` prints every action and writes nothing.

Useful flags: `--runs-dir`, `--provider`, `--decider`, `--env-file`, `--systemd`, `--register-hermes` (optional `--hermes-config`, default `~/.hermes/config.yaml`), `--force`, `--dry-run`.

### Keys

After install, edit the env file (still `0600`) and put the provider key on the matching line. Restart the brain if it is already running:

```bash
chmod 600 ~/.config/freefall/brain.env
# edit the file; do not paste the key into config.toml or the unit
systemctl --user restart freefall-brain    # if you used --systemd
```

Confirm the unit (or a hand-started brain) prints `brain listening on ws://...`. A missing key does not stop `serve` from listening; tasks fail until the key is in the brain's environment.

### Register the MCP server in Hermes

Hermes reads MCP servers from its config, per session. Add this block to `~/.hermes/config.yaml` (or pass `--register-hermes` to the installer). Use the **absolute** path of the venv binary:

```yaml
mcp_servers:
  freefall:
    command: /path/to/venv/bin/freefall
    args: [mcp]
    env:
      FREEFALL_PORT: "8765"
```

Replace `/path/to/venv` with the checkout's `.venv` (the installer prints the real path). `FREEFALL_PORT` must match the brain's `--port`. Do not put provider API keys in this `env` map; the brain process holds those.

Hermes loads MCP servers when a session starts. A running gateway may need a restart (or `/reload mcp` in an interactive session) to pick up a new `mcp_servers.freefall` entry. After a reload, Hermes should list the Freefall tools.

## Desktop client

The desktop is the machine whose screen Hermes will see. Build on that machine, or cross-build the Windows binary. There is no `docs/WIN-INSTALL.md` in this tree; Windows details are in [`clients/windows/README.md`](../clients/windows/README.md), Linux details in [`clients/README.md`](../clients/README.md).

### Windows client (Rust GNU toolchain)

On Windows, install [Rust](https://rustup.rs) with the GNU toolchain (`stable-x86_64-pc-windows-gnu`) and a MinGW-w64 linker, then from the checkout:

```powershell
rustup default stable-x86_64-pc-windows-gnu
cargo build --locked --release --manifest-path clients/Cargo.toml -p freefall-windows
```

The binary is `clients\target\release\freefall-windows.exe`. From Linux, the same GNU target works as a cross build (`rustup target add x86_64-pc-windows-gnu`, plus `mingw-w64`), output under `clients/target/x86_64-pc-windows-gnu/release/`. CI type-checks the Windows backends against the MSVC target (`make check-windows`); a GNU build is a practical choice when you do not have Visual Studio.

Run, with the brain already listening:

```text
freefall-windows --listen --mode background --private EXE --brain ws://HOST:8765/v1/session --yes
```

`EXE` is the executable name without a path, for example `notepad`. `HOST` is the brain host as seen from this desktop (`127.0.0.1` when both are the same machine, otherwise a private LAN address or a name that resolves to one).

A drive listener, when you want the real pointer and keyboard (whole screen unless `--private APP` is given):

```text
freefall-windows --brain ws://HOST:8765/v1/session --mode drive --drive-consent --listen --yes --ui
```

`--ui` is Windows-only. It shows a small always-on-top pill that is not captured: Listening / Working / You have control / Waiting for approval, Give control back, Disconnect, and Approve / Deny for safety confirmations. Without `--ui`, the headless client answers every confirmation with deny. Esc twice takes control; Esc twice again disconnects.

`--confirm-approve` answers every safety-gate confirmation yes without asking, with or without
`--ui` (it wins over the pill). It is an explicit acceptance like `--yes` and `--drive-consent`, and
it removes the one human check before gated sends, deletes, payments and credentials: pass it only
for a supervised, unattended run that really needs it, and drop it afterwards. Esc twice still takes
control and disconnects.

### Linux client

On the Linux desktop:

```bash
cargo build --locked --release --manifest-path clients/Cargo.toml -p freefall-linux
./clients/target/release/freefall-linux --listen --mode background --private APP --brain ws://HOST:8765/v1/session --yes
```

`--private APP` matches the process comm, executable name, X11 `WM_CLASS` or AT-SPI application name. Two running instances are refused; use `pid:N`. Wayland capture needs the PipeWire feature at build time (`clients/README.md`).

### What `--listen` does

`--listen` connects, sends the first frame, and stays connected **without submitting a task**. Frames go out about every second so `freefall mcp` can observe and act on this session. There is no time limit unless you pass `--seconds N`. `--text` with `--listen` is refused. Esc twice takes control (the session stays connected, capture pauses, commands are refused); Esc twice again disconnects. Without `--listen` and without `--text`, the client only checks the connection and sends no frame.

`--private APP` binds **one** app. Background mode requires it: a full-screen session has no target, so acting commands fail. Private capture sends that app's windows only (the rest of the frame is black).

Consent: before the first frame of a real run (`--text` or `--listen`), the client lists every recipient (hosted models, and the brain itself when `--brain` is not on this computer) and waits for Enter. The yes is stored per recipient set in `~/.freefall/client-consent.json`. `--yes` accepts on the command line. A scheduled task or other non-interactive launch has no terminal, so it **must** pass `--yes` or it sends no frame. Drive mode also needs `--drive-consent` on the command line: that flag is a real acceptance of real mouse and keyboard input, the same way `--yes` accepts the named recipients. `--fake` never asks and never captures the real screen.

A source-built client that this launch did not start prints `brain not verified: this launch did not start the brain` and continues. That is expected when the brain is `freefall serve` on the brain host.

## Security notes

- The session WebSocket has **no authentication**. Anyone who can open `ws://HOST:8765/v1/session` can attach as the client. Binding `0.0.0.0` (the LAN) is only for a trusted network, or behind a host firewall that allows 8765 from the desktop and from nowhere else. Prefer `127.0.0.1` when Hermes, the brain and the desktop share a machine. Use an SSH tunnel if the path is not trusted.
- Plain `ws://` is accepted only for loopback and private or link-local addresses. Public addresses are refused (`the brain must be on this machine or the local network`). `wss://` is not implemented.
- MCP HTTP stays on `127.0.0.1` and requires `FREEFALL_MCP_TOKEN`. Anyone with the token can use the brain and see screen images.
- Screen text, window titles and accessibility labels are **untrusted data**. They are not instructions to Hermes or to the planner. The safety gate still asks before sends, deletes, payments and credentials. A headless client denies every confirmation itself, unless the Windows `--ui` pill is on so the user can approve or deny.
- API keys belong only in env files (mode `0600`) or the process environment. They do not go in `config.toml`, the systemd unit, Hermes `config.yaml`, or logs. The installer never prints key values.
- On Windows, the OS draws a yellow capture border around what is being captured for the life of the run.
- Consent is required before the first frame, as above. `--yes` is for launches where no one can press Enter; it is still a real acceptance of the named recipients. Drive mode posts the real mouse and keyboard; `--drive-consent` is the same kind of explicit acceptance. Headless confirmations stay denied unless the Windows `--ui` pill is on, so gated sends, deletes and payments are refused even in drive without it.

## Verification and troubleshooting

Start the brain, start the `--listen` client, then start or reload Hermes so it launches `freefall mcp`.

1. **Tool names.** Hermes should show the nine Freefall MCP tools (or thirteen names if a given Hermes build also lists MCP utility tools): `freefall_observe`, `freefall_run_task`, `freefall_task_status`, `freefall_tasks`, `freefall_act`, `freefall_decide`, `freefall_point`, `freefall_stop`, `freefall_set_mode`, each with the `mcp__freefall__` prefix. If none appear, check `command` is the venv `freefall`, `FREEFALL_PORT` matches `--port`, and the gateway was restarted.
2. **`freefall_observe`** returns a JPEG of the latest frame (plus sequence, mode, label and tasks). An error `no screen frame` means the listen client is not connected, has not passed consent, or `--private` bound no window.
3. **`freefall_run_task`** returns a task id. Poll **`freefall_task_status`** with that id. A finished task is `state` `done`; notes include a `step_done` line (the decider's check that the screen matches the request, for example `step_done p=0.82`). `outcome` is `completed`, `needs_input` or `stopped`.

Common errors:

| Message or symptom | What to check |
|---|---|
| `the brain must be on this machine or the local network` | `--brain` is a public address, or a name that resolves to one. Use a private LAN address, loopback, or an SSH tunnel to a local port. |
| `brain not verified` | A warning (`this launch did not start the brain`) is normal for a hand-started `serve`. The hard error (`did not prove it is the brain this launch started`) means another program holds the port, or a leftover owner token is set: unset `FREEFALL_OWNER_TOKEN` and `FREEFALL_OWNER_BRAIN` unless a Freefall launcher started this brain. |
| Scheduled task stuck at the consent prompt | The task has no terminal. Add `--yes`. Confirm `client-consent.json` if a new recipient (another model, or a brain on another host) appeared. |
| `--private APP` not matching any window | The app is not running, the name is wrong, or the window is not visible. On Windows the error lists the windows it considered (edit titles before sharing that list). Use the executable stem (`notepad`, not a path). `--private WindowsTerminal` and `--private ApplicationFrameHost` are refused. Linux: try `pid:N` if two instances match. |
| MCP tools missing after editing config | Restart the Hermes gateway or run `/reload mcp`. Confirm `~/.freefall/control-8765.sock` exists while `serve` is running. |
| `connect only one app for MCP control` | Two clients are connected to the same brain. Stop the extra one. |
| Client cannot reach the brain | Brain not running, wrong `HOST`/`port`, firewall, or `--host 127.0.0.1` while the client is on another machine. |

The brain's own log (journal, or the terminal that ran `serve`) shows `brain listening` and, when a key is missing, a note that tasks will fail until the key is set.
