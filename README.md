# sup

One command to update everything on your machine.

`sup` runs your update jobs (Homebrew, Rust, Go tools, Node package managers, and whatever else you add) from a single TOML file. Jobs that can run side by side do, each in its own live output pane, and you get a summary at the end showing what passed, what failed, and where the logs are.

It runs on macOS and Linux.

## Install

```bash
cargo install --locked --git https://github.com/kellen-miller/sup
```

This installs `sup` plus two small helper binaries it calls, `sup-askpass` and `sup-rust-update`. Rust 1.89 or newer is required.

## Usage

```bash
sup                 # run every job
sup plan            # show what would run, without running it
sup list            # print job names
sup last            # print the summary of the most recent run
```

Pick jobs with `--only` and `--skip`. Both take job names or aliases, can be repeated, and accept comma-separated lists. `--skip` wins when a job matches both.

```bash
sup --only brew,rustup
sup --skip mas
```

Other flags:

| Flag | Effect |
| --- | --- |
| `--config FILE` | Use this config instead of the default |
| `--no-tui` | Print plain output instead of the dashboard |
| `--tail N` | Lines of output shown per failed job (default 40, `0` hides them) |
| `--no-copy` | Don't copy the failure report to the clipboard |
| `--log-retention-days N` | Keep logs from the previous N days for this run |
| `--no-log-cleanup` | Don't delete old logs on this run |

`sup last --copy` copies the last summary to the clipboard instead of printing it.

### Dashboard keys

| Key | Action |
| --- | --- |
| `Tab` / `Shift-Tab` | Select a pane |
| `[` / `]` | Previous / next page of panes |
| `Up` / `Down`, `Page Up` / `Page Down`, mouse wheel | Scroll the selected pane |
| `End` | Go back to following live output |

## Configuration

Out of the box, `sup` uses the jobs in [config.toml](config.toml). Each one is skipped if the tool it updates isn't installed, so the defaults are safe to run anywhere.

Your own config layers on top of those defaults: you keep getting the built-in jobs as they improve, and only write down what you want different. Create it with:

```bash
sup config init
```

That writes a starter file to `$XDG_CONFIG_HOME/sup/config.toml` (`~/.config/sup/config.toml` if `XDG_CONFIG_HOME` is unset). It will not overwrite an existing file, and `sup` never reads config from the current directory. Run `sup plan` to see the combined result.

```toml
version = 1

# Skip built-in jobs.
remove = ["mas", "gcloud"]

# Change a built-in job. Only the fields you set are replaced.
[[override]]
name = "brew-upgrade"
command = ["brew", "upgrade"]

# Add your own job. It runs after the built-in ones in its phase.
[[add]]
name = "dotfiles"
label = "Dotfiles"
phase = "parallel"
command = ["git", "-C", "$HOME/dotfiles", "pull", "--ff-only"]
required_commands = ["git"]
required_paths = ["$HOME/dotfiles"]

# Add an alias, or replace a built-in one of the same name.
[aliases]
mine = ["dotfiles"]

# Change individual run settings.
[run]
retention_days = 7
```

`remove` and `override` must name a built-in job, and `add` must not; `sup` reports an error otherwise, so a typo can't silently do nothing. In TOML, `remove` has to come before the first `[[...]]` or `[...]` section.

### Job fields

| Field | Meaning |
| --- | --- |
| `name` | Unique name, used with `--only` and `--skip` |
| `label` | Display name in the dashboard and summary |
| `phase` | `core` jobs run first, one at a time, in order. `parallel` jobs run together afterwards. |
| `command` | The program and its arguments. This is not a shell string; use `["sh", "-c", "..."]` if you need a shell. |
| `required_commands`, `required_paths`, `required_env` | What must exist for the job to run |
| `optional` | When requirements are missing: `true` (the default) skips the job, `false` fails it |
| `auth` | `none` (default), `on-demand`, or `preflight`. See [Authentication](#authentication). |
| `log_name` | Log file name, if you don't want the default |

`$HOME` and other environment variables are expanded in commands and paths.

An alias groups jobs under one selector. With the built-in `brew` alias, `sup --only brew` runs every Homebrew job.

The `[run]` table holds the settings for log retention and clipboard copying; see the comments in [config.toml](config.toml).

### Replacing the defaults entirely

A config that lists `[[jobs]]` is standalone: `sup` runs exactly those jobs and ignores the built-in ones. Copy [config.toml](config.toml) as a starting point. `[[jobs]]` cannot be combined with `add`, `override`, or `remove`.

### Migrating a YAML config

Older versions of `sup` used YAML. Convert a file once with:

```bash
sup config migrate --from old-config.yaml --to config.toml
```

Neither file is overwritten, and the result is a standalone config. Homebrew jobs that used `sudo_preflight` are switched to `auth = "on-demand"`, and `sup` tells you when it does.

## Authentication

Some updates need `sudo`. Set `auth` on those jobs:

- `on-demand`: `sup` asks for your password only if the command actually requests it. Use this for Homebrew.
- `preflight`: `sup` validates `sudo` right before the job starts.
- `none`: `sup` stays out of it.

The prompt appears inside the dashboard. Your password is handed to that one request and then wiped from memory; it is never stored or reused. `sup` does not modify sudoers, PAM, or Homebrew, so your system may still ask again when its own policy says so.

When there is no terminal to prompt on, a job that needs a password fails instead of hanging.

## Logs and summaries

Each run gets a directory under `~/.cache/sup/runs/` containing the full output of every job and a `summary.md` you can paste into an issue or chat.

When a job fails, that summary is copied to your clipboard. Turn this off with `--no-copy` or `copy_failure_report = false` under `[run]`.

Old run directories are deleted at the start of each run. By default only today's are kept; raise `retention_days` under `[run]` to keep more.

## Development

Install [mise](https://mise.jdx.dev) and run `mise install` for the pinned `uv`; Rust comes from `rust-toolchain.toml`.

CI runs a shared Rust lint and format policy from [kellen-miller/ci](https://github.com/kellen-miller/ci), so plain `cargo fmt` and `cargo clippy` won't match it. To run the same checks locally, check out the revision pinned in [.github/workflows/rust.yml](.github/workflows/rust.yml):

```bash
sup_ci_checkout="$(mktemp -d)"
git clone --filter=blob:none https://github.com/kellen-miller/ci.git "$sup_ci_checkout"
git -C "$sup_ci_checkout" checkout --detach c881357c2502f3bcd9abf1e4c4bc3f4cf4460989
```

Then, from this repository:

```bash
RUNNER_TEMP="$(mktemp -d)" SETUP_TOOLCHAIN=false WORKING_DIRECTORY="$PWD" \
  CHECKS="fmt clippy test build" BUILD_PROFILE=release \
  bash "$sup_ci_checkout/.github/actions/run.sh" rust-check
uvx yamllint==1.38.0 --strict .
actionlint
git diff --check
cargo run --locked -- plan
cargo run --locked -- list
```

Tests only run synthetic commands from temporary configs. Use `sup plan` to preview real jobs; don't run them as part of development.

CI checks on each pull request:

| Check | Scope |
| --- | --- |
| Formatting validation | Rust formatting |
| Static analysis | Compiler warnings and Clippy |
| Package tests and release build (Linux, macOS) | Tests, doctests, and a release build on each OS |
| Style validation | YAML formatting |
| Workflow validation | GitHub Actions syntax and security |
| Config validation | `renovate.json` |
| JSCPD scan | Duplicated code, 5% limit |

The summary layouts are [Askama](https://askama.rs) templates in [templates/](templates/).

## License

[MIT](LICENSE)
