# AGENTS.md

## Project

`sup` is a Rust CLI for local update jobs. It supports macOS and Linux, reads TOML at runtime, and accepts YAML only through explicit migration. Keep the project portable: do not hardcode a contributor's home directory, repository path, machine-specific commands, or personal skills layout.

## Development Commands

Use Cargo for runtime previews and the pinned shared CI script for validation. Rust policy comes from the exact `kellen-miller/ci` revision in `.github/workflows/rust.yml`; plain `cargo fmt` and `cargo clippy` do not apply it. Do not copy policy files or add inline lint suppressions. Bash is an external validation tool, not a SUP runtime dependency.

Prepare a checkout once (see README):

```bash
sup_ci_checkout="$(mktemp -d)"
git clone --filter=blob:none https://github.com/kellen-miller/ci.git "$sup_ci_checkout"
git -C "$sup_ci_checkout" checkout --detach c881357c2502f3bcd9abf1e4c4bc3f4cf4460989
```

Before claiming work complete, run from SUP's checkout:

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

The policy enforces 120-column stable formatting, warnings-as-errors, error handling, documented unsafe boundaries and function complexity/size limits. Favor cohesive lifecycle code over helper chains when resolving diagnostics. Keep the local policy checkout aligned with the action pin.

## Runtime Safety

Do not execute configured update jobs unless the user explicitly asks for a real update run. Preview jobs with `sup plan`. Tests may execute only explicit temporary configs containing local synthetic commands, with isolated HOME, cache, config, and PATH.

## Config Guidance

The default config is `$XDG_CONFIG_HOME/sup/config.toml`, or `$HOME/.config/sup/config.toml` when XDG_CONFIG_HOME is unset. If no default config exists, embedded `config.toml` jobs are used. Never discover config from the working directory.

A config without `jobs` layers on the embedded defaults through `add`, `override`, and `remove`; `config.user.toml` is the starter that `sup config init` writes. A config with `jobs` is standalone and replaces the defaults. Tests must use standalone configs so they never pick up real update jobs.

- Use `$HOME` for home-relative paths.
- Keep personal integrations out of the shipped defaults; they belong in the user's own config, located through environment variables and guarded by `required_env`.
- Add `required_env`, `required_commands`, or `required_paths` so missing local setup is skipped or failed intentionally.
- Keep `optional = true` for jobs that depend on tools not everyone has.
- YAML parsing belongs only to `sup config migrate`; TOML is the runtime format.

## CI

Check names and scopes are listed in [README.md](README.md#development). Before pushing, also run CPD with the version pinned by the shared action. Use the repository `.jscpd.json` when present; otherwise reference `config/jscpd.json` from the CI revision pinned in `.github/workflows/code-duplication.yaml`. Keep the default policy shared.
