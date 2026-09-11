# Setting up ayeaye on a guest machine

A runbook for a coding agent. It installs ayeaye on this computer, points its
voice features at a llama-swap somebody else runs, and gets the phone opening
it over the owner's own Tailscale network. Follow it top to bottom; every step
ends with a check that says whether it worked.

Two values come from whoever runs the llama-swap. Get them before starting:

| placeholder | what it is |
|---|---|
| `LLAMA_URL` | the backend address, e.g. `https://llama.example.test` |
| `LLAMA_KEY` | the bearer key minted for this machine, starts with `ak_` |

## Ground rules for the agent

- Run only ayeaye's own verbs plus read-only probes. ayeaye detects tmux,
  Tailscale, and coding agents; it configures none of them.
- Three actions change something beyond this user's home directory and need
  the human's explicit yes each time: installing a package, running
  `tailscale up` or `tailscale serve`, and `ayeaye service enable`. Show the
  command, say what it does, wait for the yes.
- Never paste `LLAMA_KEY` or the ayeaye token into a chat log, a commit, or a
  command line that shows up in `ps`. They go in files with `0600` permissions.
- `ayeaye check` exit codes: 0 done, 1 something unfinished (read the FAILED
  lines), 2 the lock is off (something answered without the token). On 2, stop
  and tell the human before anything else.

## 1. Prerequisites

Supported: Linux or macOS, x86-64 or arm64. Windows is not supported.

Confirm what is here:

```sh
command -v tmux curl ffmpeg tailscale claude codex
```

- `tmux` is required. ayeaye reads agents through tmux panes.
- `curl` is required. ayeaye makes its own requests with it.
- `ffmpeg` is required for voice, not for anything else.
- `tailscale` is how the phone reaches this machine. Ask the human to install
  it on this computer and on their phone, logged into the same tailnet, before
  step 5.
- At least one of `claude` or `codex` should be installed. ayeaye shows
  whatever it finds at runtime.

Missing packages: print the install command for this platform (`apt`, `dnf`,
`pacman`, `brew`) and wait for the yes.

## 2. Install

```sh
curl -fsSL https://raw.githubusercontent.com/LioraLabs/ayeaye/main/install.sh | sh
ayeaye --version
```

The installer downloads the newest release, verifies it against the published
checksums, puts `ayeaye` on PATH, and runs setup once. The version must be
0.6.3 or newer. Older builds do not send the bearer key and voice will fail
with 403.

## 3. Setup

```sh
ayeaye setup
```

Read what it prints. It mints the access token, writes
`~/.config/ayeaye/env`, and writes a user service definition. It asks about one
thing only, starting the service at login, and with no terminal it declines
and prints the command instead. Relay that question to the human. On yes:

```sh
ayeaye service enable
ayeaye check
```

Expect `backend` to fail at this point. The next step fixes it.

## 4. Voice

Append to `~/.config/ayeaye/env` (create it if setup did not):

```sh
AYEAYE_LLAMA_SWAP=LLAMA_URL
AYEAYE_LLAMA_SWAP_KEY=LLAMA_KEY
```

Substitute the real values. Then:

```sh
chmod 600 ~/.config/ayeaye/env
ayeaye model ls
```

`model ls` lists what the backend serves. If it reports HTTP 401 or 403, the
key is wrong or was revoked. If nothing answers, the address is wrong or the
backend is down. Do not proceed until it lists models.

Choose the two parts. The names are keys in the backend's config, and the
owner will say which ones. For the reference deployment they are:

```sh
ayeaye model use speech whisper
ayeaye model use cleanup qwen3.6-35b-a3b
```

`ayeaye model choose` does the same interactively and smoke-tests each model
before writing anything. A first request can take a minute while the backend
loads a cold model. A timeout on the first try followed by success on the
second is normal.

Restart so the daemon rereads the file:

```sh
ayeaye service stop
ayeaye service start
ayeaye check
```

`backend` should now read ok.

## 5. Reach it from the phone

ayeaye binds to `127.0.0.1:8911` and stays there. Tailscale Serve puts an
HTTPS name in front of it, which browsers need before they allow
notifications.

Check the mesh is up:

```sh
tailscale status
```

If it says the machine is logged out, the human runs `tailscale up`. Do not
run it for them. Then, with the human's yes:

```sh
tailscale serve --bg http://127.0.0.1:8911
tailscale serve status
```

The status line names the HTTPS address, shaped like
`https://machine.tailnet-name.ts.net`. Add that host to the settings file so
ayeaye's own host gate accepts it and `check` can verify it:

```sh
AYEAYE_ALLOWED_HOSTS=machine.tailnet-name.ts.net
```

Restart and check again:

```sh
ayeaye service stop
ayeaye service start
ayeaye check
```

`hosts`, `https`, and `mesh` should all read ok. `hosts` failing right after
editing the file means the daemon started before the edit. Restart once more.

## 6. Log the phone in

The phone logs in once with a link that carries the token. Build it without
echoing the token into the conversation:

```sh
printf 'https://%s/?token=%s\n' machine.tailnet-name.ts.net "$(cat ~/.local/state/ayeaye/token)" > ~/ayeaye-login.txt
chmod 600 ~/ayeaye-login.txt
```

Tell the human the link is in `~/ayeaye-login.txt`. They open it on the phone
while the phone is on the same tailnet, then:

1. Add the page to the home screen, so it runs as an app.
2. Open it from the home screen and tap **enable notifications**.

Delete the file afterwards. The same token is what a second device would use.

## 7. Run an agent it can see

Agents must run inside tmux:

```sh
tmux new -s work
claude
```

The phone's sessions view shows the pane within a few seconds. Tap it for the
live terminal or the transcript. Dictation records on the phone, transcribes
and cleans up on the backend, and types the result into the pane.

## 8. Done when

```sh
ayeaye check
echo $?
```

prints 0, and the phone shows a running agent. Save nothing else. Everything
ayeaye needs is in `~/.config/ayeaye/env` and `~/.local/state/ayeaye/`.

## If something is off

- **backend FAILED, HTTP 401 or 403**: the key. Ask the owner to check
  their key list and re-issue if needed.
- **backend FAILED, "not serving X"**: the model name. `ayeaye model ls`
  shows the real names.
- **backend unknown, nothing answered**: the address, or the owner's backend
  is off the air.
- **https unknown**: `tailscale serve status` shows nothing, or the name in
  `AYEAYE_ALLOWED_HOSTS` does not match it exactly.
- **check exit 2**: stop. Something answered without the token. Report it to
  the human verbatim.
- **service skipped**: this machine has no user service manager. `ayeaye
  serve` by hand is supported. `ayeaye service status` prints the commands.

More detail on any check line: the project README, and
`ayeaye service status`, `ayeaye model ls`, `tailscale serve status`.
