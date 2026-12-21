---
title: Development
description: How the code is laid out, how to build and test it, and the licences.
---

Hora is a small Cargo workspace in Rust (edition 2024), MIT-licensed, at
[github.com/uplg/hora](https://github.com/uplg/hora).

## Architecture

| Crate | What it holds |
| --- | --- |
| `hora-notify` | The `Notifier` trait, the `Event` type, the dispatcher, and the ten channels (Telegram, Discord, Slack, Matrix, ntfy, Gotify, Pushover, email, Free Mobile, webhook). Add a channel by implementing the trait. |
| `hora-core` | Configuration and its validation, the probes, SQLite storage and migrations, certificate and domain checks, the per-monitor scheduler, alert grouping, the peer mesh, and the supervisor that owns the live config and reconciles monitor tasks on reload. |
| `hora-web` | The axum router, the view model, the pages (written with maud: markup as Rust functions, escaped by default), the JSON API and its OpenAPI document. |
| `hora` | The binary: it wires the rest together and holds the CLI subcommands. |

Migrations and templates are compiled into the binary, so a release is one
file. The Docker image is a static musl build on Alpine.

## Build and run

```sh
git clone https://github.com/uplg/hora && cd hora
cp config.example.toml config.toml   # then edit
cargo run -p hora
```

Building needs Rust 1.99.1 or later, a C toolchain and `cmake`, for
`aws-lc-rs` (the rustls crypto provider).

## Quality gate

`just gate` runs the checks of CI that need only your machine:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo deny check      # licences, advisories, banned crates
cargo audit           # and again for fuzz/Cargo.lock
cargo test --workspace --locked
(cd fuzz && RUSTFLAGS="--cfg fuzzing" cargo check --locked --bins)
python3 brand/src/tokens.py --check   # design tokens in step with their source
```

CI adds what needs Docker (the MQTT monitors against a Mosquitto broker, the
image's smoke test: `just mqtt-integration`, `just image-smoke`) and a build
with the oldest Rust the project promises.

`just fix` applies formatting and the machine-applicable lints. `just deps`
reports what is behind on every surface (crates, these docs, pinned Actions,
base images) without changing anything.

## Changing a design token

Colours, fonts, the type scale, spacing and radii live once, in
`brand/tokens.json`. Edit that file, then run `just tokens`
(`python3 brand/src/tokens.py`, standard library only): it rewrites the marked
`tokens:begin` / `tokens:end` region of every copy, which are the stylesheet
(`crates/hora-web/assets/hora.css`), the brand gallery, this site's theme
(`docs/src/styles/custom.css`, `docs/src/code-themes.mjs`) and the few Rust
constants (the heatmap's tiers, `theme-color`). Never edit between the
markers: `just tokens-check`, part of the gate and of CI, fails with a diff
when a copy and the source disagree. Commit `tokens.json` and the regenerated
files together.

## These docs

The site is [Starlight](https://starlight.astro.build/), in `docs/`, built
with Bun and deployed to GitHub Pages by the Docs workflow:

```sh
cd docs
bun install --frozen-lockfile
bun run dev      # http://localhost:4321/hora/
bun run build
```

The [changelog page](/hora/changelog/) renders the repository's
`CHANGELOG.md` directly, so there is one file to edit.

## Licences

Hora is under the [MIT licence](https://github.com/uplg/hora/blob/main/LICENSE).

The status page embeds [Cal Sans](https://github.com/calcom/font), Fraunces
and Mona Sans Mono, under the SIL Open Font License: the licences sit next to
the fonts in
[`crates/hora-web/assets/fonts/`](https://github.com/uplg/hora/tree/main/crates/hora-web/assets/fonts).
This site also uses Fraunces, Borel Display and Mona Sans Mono, all under
the same licence; the licence files sit next to the fonts in
`docs/public/fonts/`.
