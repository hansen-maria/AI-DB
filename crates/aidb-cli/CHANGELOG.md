# Changelog – aidb (AI-DB command-line client)

## 0.2.0

Needs an AI-DB server with server-side forwarding (backend 1.1.0); `aidb
status` shows the server version.

### Changed

- **`aidb annotate` is now `aidb identify`.** Hash lookup in one step
  (submit, wait, download) – same options as before. Scripts using
  `aidb annotate` from v0.1 should switch to `aidb identify`; otherwise they
  start Bakta runs from now on.
- `aidb submit` and `aidb identify` wait for a free slot when the server's
  limit of active jobs per owner is reached, instead of failing with 429.

### Added

- **`aidb annotate`**: `aidb identify`, then the AI-DB server forwards the
  proteins without a match to Bakta; the Bakta results are saved next to the
  AI-DB results (`<name>_bakta.tsv`, `.json`, `.faa`,
  `_hypotheticals.tsv`). Options `--recheck`, `--no-contribute`,
  `--baktfold` (refused until the Bakta Web API supports it for proteins).
- `aidb job bakta run|status|download` – the same, step by step.
- Exit code 130 when waiting is interrupted with Ctrl+C.

## 0.1.0

First release: `status`, `db info`, `auth init|import|show`, `submit`,
`job show|wait`, `jobs`, `download`, `annotate` (hash lookup in one step),
`completions`.
