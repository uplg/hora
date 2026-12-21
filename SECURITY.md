# Security policy

Hora watches other services, holds the tokens of your notification
channels and often faces the internet. A vulnerability in it is taken
seriously, and a report is welcome whatever its size.

## Supported versions

Hora is before 1.0 and fixes go into the latest release only.

| Version                | Supported |
| ---------------------- | --------- |
| Latest `0.x` release   | Yes       |
| Any earlier release    | No        |

A security fix ships as a new patch release and a new image on
`ghcr.io/uplg/hora`. If you run an earlier version, the fix is to upgrade;
[`UPGRADES.md`](UPGRADES.md) lists what changes between versions.

## Reporting a vulnerability

**Do not open a public issue, pull request or discussion for a
vulnerability.**

Report it privately through GitHub:
**[Report a vulnerability](https://github.com/uplg/hora/security/advisories/new)**
(the repository's *Security* tab, then *Report a vulnerability*). Only the
maintainer sees the report, and it gives a private place to work on the
fix with you.

If you cannot use GitHub, write to <leonard@synthe.se> with a subject that
starts with `[hora security]`.

A report is easiest to act on when it has:

- the Hora version (`hora --version`) or the image tag or digest, and how it
  runs (Docker, binary, behind which reverse proxy);
- the part of the configuration that matters, **with tokens and secrets
  removed**;
- the steps to reproduce it, or a proof of concept;
- what an attacker gains, and what they need to start with (no access, a
  view token, a push token, a peer's token, ...).

Please test against your own instance only, and do not read, change or
delete data that is not yours.

## What to expect

Hora has one maintainer, who answers quickly: a report is usually read the
day it arrives. The targets:

| Step                                   | Target                          |
| -------------------------------------- | ------------------------------- |
| Acknowledging the report               | within 24 hours                 |
| A first assessment (accepted or not)   | within 3 days                   |
| A fix released, for an accepted report | within 7 days, sooner if severe |

You are kept informed along the way, and told if a target will be missed
and why.

## Disclosure

Hora follows coordinated disclosure:

1. The fix is prepared in a private fork attached to the advisory.
2. A patch release is published, with the fix noted in
   [`CHANGELOG.md`](CHANGELOG.md).
3. The GitHub Security Advisory is published with the release, with a CVE
   requested through GitHub when the issue warrants one.
4. You are credited in the advisory, unless you prefer not to be.

Please keep the details private until the advisory is published,
or for 90 days after your report, whichever comes first.

## Scope

In scope, in the latest release and on `main`:

- reading a private monitor, its failure detail or the operator's view
  without the token that grants it, or one token reaching further than its
  role (`view_token` authorising a write, a group token seeing another
  group);
- bypassing or forging authentication on the API, the push endpoints or
  between peers;
- a secret (channel token, access token, `${VAR}` value) leaking into the
  status page, the API, the logs, a notification or a badge;
- memory safety, a crash or resource exhaustion caused by untrusted input:
  an HTTP request, a push heartbeat, a peer's message, or the response of a
  monitored target (HTTP body, TLS certificate, DNS answer, MQTT or
  STARTTLS exchange);
- injection (HTML, headers, SQL) through such input;
- a flaw in the published image or the release pipeline that lets someone
  alter what users pull.

Out of scope:

- what a person who can edit `config.toml` or holds the operator's
  `auth_token` can do. They are the operator: that Hora connects to the
  targets they configure, internal addresses included, is the purpose of
  the tool and not request forgery;
- an instance exposed without TLS, or with `trusted_proxies` set for a
  proxy that is not there;
- a weakness in a monitored service, a notification provider or a
  dependency that Hora's use of it does not make exploitable (report it
  upstream, and say so here if Hora needs to move off a version);
- volumetric denial of service, and findings that need physical access or
  a compromised host;
- reports from a scanner with no demonstrated impact.

If you are unsure whether something is in scope, report it privately
anyway.

## How Hora is built

What already stands between a mistake and a release:

- `unsafe` code is forbidden across the workspace.
- `cargo-deny` checks advisories, licences and sources on every push, pull
  request and tag; a known advisory fails the build. `cargo-audit` runs
  again every day and opens an issue on a new advisory.
- Parsers that read untrusted input (configuration, HTTP requests, the peer
  wire format, certificates, remote JSON, Kuma imports) have fuzz targets
  in [`fuzz/`](fuzz), which CI keeps building.
- Every GitHub Action is pinned to a commit and every container image the
  build starts from to a digest, and each job runs with the least
  permissions it needs.
- The image runs as an unprivileged user (`10001`) and is published with
  build provenance and an SBOM.

## Verifying an image

Each release image carries a SLSA provenance attestation and an SBOM. To
read them:

```sh
docker buildx imagetools inspect ghcr.io/uplg/hora:0.15.0 \
  --format '{{ json .Provenance }}'
docker buildx imagetools inspect ghcr.io/uplg/hora:0.15.0 \
  --format '{{ json .SBOM }}'
```

For a deployment that must not move, pin the image by digest
(`ghcr.io/uplg/hora@sha256:...`) rather than by tag.

## Running Hora safely

- Keep `bind` on loopback behind a reverse proxy that terminates TLS, and
  set `trusted_proxies` to the number of proxies really in front.
- Give every token at least 16 random characters (`openssl rand -hex 16`)
  and pass it through the environment (`${HORA_AUTH_TOKEN}`), not in the
  file.
- Hand out `view_token` or a group token where reading is enough; keep
  `auth_token` for the operator.
- Send tokens in the `Authorization: Bearer` header. A `?token=` URL ends
  up in browser history and proxy logs.
- Follow the releases: a security fix is only in the latest one.
