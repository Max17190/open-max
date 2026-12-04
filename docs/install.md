# Install

Prebuilt binaries support **macOS** and **Linux** (`x86_64` and `arm64`; Linux auto-selects glibc or static musl when glibc < 2.35, including Alpine/slim containers). Windows is unsupported.

| Method | Command | Notes |
| --- | --- | --- |
| **Homebrew** | `brew install Max17190/tap/openmax` | macOS and Linux |
| **Shell installer** | `curl -fsSL https://useopenmax.dev/install.sh \| sh` | Verifies SHA-256 with `sha256sum` or `shasum -a 256` (skips with a message if neither exists; use the manual tarball method below if verification is required), installs to `~/.openmax/bin`, updates shell profile (`source ~/.openmax/bin/env` in current shell), prints first command |
| **bun / npm** | `bun install -g openmax-cli` or `npm install -g openmax-cli` | Package is `openmax-cli`, binary is `openmax`; launcher runs under `node` or `bun` and fetches/caches native binary on first run |
| **Cargo** | `cargo install openmax --locked` | Requires [Rust](https://rustup.rs) >= 1.89 |
| **From source** | `git clone https://github.com/Max17190/open-max.git && cd open-max && cargo install --path crates/tui --locked` | Or `cargo run --release -p openmax` |
| **Manual tarball** | Download archive + `sha256.sum` from [GitHub Releases](https://github.com/Max17190/open-max/releases) | Verify checksum before extracting |

Shell installer env vars:

| Variable | Effect |
| --- | --- |
| `OPENMAX_NO_MODIFY_PATH=1` | Skip editing shell profile (`curl -fsSL https://useopenmax.dev/install.sh \| OPENMAX_NO_MODIFY_PATH=1 sh`) |
| `OPENMAX_INSTALL_DIR=<dir>` | Override install directory (default `~/.openmax/bin`) |

Next: [Getting started](getting-started.md#use).

## Updating

| Command | Behavior |
| --- | --- |
| `/update` (in TUI) | Ends session, runs the matching installer (`brew upgrade openmax`, `npm`/`bun`/`pnpm` global update, or shell installer into the same directory), and resumes the same session (`openmax --session <id>`) |
| `openmax --update` | Same update from a shell |

Update check:
- Interactive sessions of installed releases check `api.github.com` at most once per day (`User-Agent: openmax/<version>`, cached in `~/.openmax/update-check.json`) and only notify — never auto-install.
- Disabled automatically in `-p`, `--stdio`, `--subagent`, `--check`, and source/cargo builds, or explicitly via `OPENMAX_NO_UPDATE_CHECK=1` (`/status` shows current state).
- Release notes report exact built-in prompt byte diffs; see [FAQ](faq.md#does-a-release-change-the-built-in-prompt).
