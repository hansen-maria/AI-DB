# aidb – AI-DB command-line client

Command-line client for [AI-DB](https://ai-db.computational.bio), the hash-based,
alignment-free annotation service for bacterial proteins.

> Work in progress (currently: v0.2).

## Installation

Prebuilt binaries for Linux (static, also for HPC nodes), macOS and Windows are
attached to the [GitHub releases](https://github.com/hansen-maria/AI-DB/releases)
(tags `aidb-cli-v…`), each with a one-line installer:

```bash
# Linux / macOS – the exact command is shown in the release notes
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/hansen-maria/AI-DB/releases/download/aidb-cli-v0.2.0/aidb-cli-installer.sh | sh
```

From source (Rust toolchain required):

```bash
cargo install --locked --git https://github.com/hansen-maria/AI-DB aidb-cli
```

### Shell completions

```bash
aidb completions bash > ~/.local/share/bash-completion/completions/aidb
aidb completions zsh  > ~/.zfunc/_aidb        # with fpath+=~/.zfunc in ~/.zshrc
aidb completions fish > ~/.config/fish/completions/aidb.fish
aidb completions powershell >> $PROFILE
```

## Access token

Your jobs belong to a random access token. Use the same token as in the web
interface, so web and CLI jobs belong together:

```bash
# Web interface: Jobs → Access token → Copy, then paste when asked
aidb auth import

# or the downloaded file / a pipe
aidb auth import --file aidb-token.env
pbpaste | aidb auth import

# no web jobs yet? create a new token
aidb auth init

aidb auth show            # masked
aidb auth show --reveal   # full token, e.g. for a CI secret
```

Tokens are saved per server in `~/.config/aidb/credentials.toml` (Windows:
`%APPDATA%\aidb\`, override with `AIDB_CONFIG_DIR`), readable only by you.
`AIDB_TOKEN` takes precedence, which suits CI and HPC jobs.

## In one step

```bash
# Submit, wait, download: results/proteins_annotations.tsv and .gff3
aidb identify proteins.faa -f tsv,gff3 -d results/

# A whole folder, only the unmatched sequences as FASTA (for Bakta or Psos)
aidb identify data/*.faa -f fasta --only unmatched -d unmatched/
```

`aidb identify` was called `aidb annotate` in v0.1 – `aidb annotate` now
also forwards the unmatched proteins to Bakta (next section).

Batches larger than the server's limit of active jobs per owner (shown by
`aidb status`) are fine: the CLI waits for a free slot before each upload.

## Annotating the unmatched proteins with Bakta

```bash
# identify + Bakta for every protein without a match, in one step
aidb annotate proteins.faa -f tsv -d results/
#   results/proteins_annotations.tsv            AI-DB (hash lookup)
#   results/proteins_bakta.tsv / .json / .faa   Bakta, for the unmatched proteins
#   results/proteins_bakta_hypotheticals.tsv

# also re-check proteins found only in the AI-DB annotations DB
aidb annotate proteins.faa --recheck -d results/

# keep the Bakta annotations out of the AI-DB annotations DB
aidb annotate proteins.faa --no-contribute -d results/
```

The AI-DB server runs Bakta: it keeps running when the CLI stops (Ctrl+C only stops waiting) and the Bakta access data never leave the server. By default the annotations are added to the AI-DB annotations DB, so later lookups find them – only MD5 hashes and annotations are stored, never the sequences. Jobs where every protein was found are not forwarded. `--baktfold` (Bakta + Baktfold) is refused until the Bakta Web API offers Baktfold for proteins.

Step by step, e.g. for a job identified earlier or after Ctrl+C:

```bash
aidb job bakta run 3f2b8c1e-…              # start, returns right away
aidb job bakta status 3f2b8c1e-… --wait    # progress; exit 5 if Bakta failed
aidb job bakta download 3f2b8c1e-… -d results/
```

Inputs and output paths are checked before the first upload; existing result
files are only replaced with `--force`. Exit code 0 means every file was
annotated and saved, 5 that all jobs failed, 9 that some did.

## Jobs

```bash
# Upload protein FASTA (plain or gzipped, max. 100 MB each); one job per file
aidb submit proteins.faa
aidb submit sample_*.faa.gz
aidb submit genome.faa --name "E. coli K-12"

# Status and match counts (job ID or web link)
aidb job show 3f2b8c1e-5d4a-4e7b-9a6c-1d2e3f4a5b6c

# Wait with progress bars; exit 0 = completed, 5 = failed, 6 = timeout
aidb job wait 3f2b8c1e-… 7c1d9a20-… --max-wait 30m

# In scripts: only the job ID, then wait quietly
JOB=$(aidb submit sample.faa -q)
aidb job wait "$JOB" -q && echo done

# Your jobs, newest first
aidb jobs
aidb jobs --status completed --search sample --all

# Results of a completed job (one file per format)
aidb download 3f2b8c1e-… -f tsv,json -d results/
aidb download 3f2b8c1e-… -f fasta --only unmatched --stdout > unmatched.faa
aidb download 3f2b8c1e-… --wait        # still running? wait first
```

Download filters (same as the web interface's sequence table): 
- `--only bakta-db|bakrep-db|aidb-db|matched|unmatched` (`bakrep-db` needs a server with BakRep support)
- `--search TEXT`
- `--min-length` / `--max-length`
- `--cog CODE`
- `--ec-class 1–7`
- `--has-gene`
- `--has-product`

Filtered files are named `…_filtered_annotations.<ext>`. Downloads are owner
only and are written to a temporary file first, so an interrupted download
never leaves a truncated result behind.

Files are checked locally before the upload: FASTA format, size limit and
protein content. Nucleotide FASTA is rejected – translate the genes first
(e.g. with Bakta or Prodigal). `submit` needs an access token (see above), so
the jobs stay yours to manage.

## Server

```bash
aidb status               # health, version, compatibility with this CLI
aidb db info              # Bakta DB release, AI-DB annotations DB status
```

| Option            | Environment     | Default                            |
|-------------------|-----------------|------------------------------------|
| `--server <URL>`  | `AIDB_SERVER`   | `https://ai-db.computational.bio`  |
| `-o human\|json`  | `AIDB_OUTPUT`   | `human`                            |
| `--timeout <S>`   |                 | `30`                               |

Data goes to stdout, hints and errors to stderr. Only the JSON output is meant
for parsing.

## Exit codes

| Code | Meaning                                       |
|------|-----------------------------------------------|
| 0    | success                                       |
| 1    | general error                                 |
| 2    | wrong usage                                   |
| 3    | not authorized / no access token              |
| 4    | not found                                     |
| 5    | job failed                                    |
| 6    | timeout while waiting for a job               |
| 7    | server not reachable or temporarily failing   |
| 8    | input rejected                                |
| 9    | partially successful batch                    |
| 130  | interrupted (Ctrl+C) while waiting            |

## Support

Questions and collaboration inquiries:
[ai-db@computational.bio](mailto:ai-db@computational.bio).
Bug reports and feature requests: [GitHub Issues](https://github.com/hansen-maria/AI-DB/issues).
Help, FAQ, user manual and citation notes: [ai-db.computational.bio/about](https://ai-db.computational.bio/about).

## Feedback / de.NBI User Survey

AI-DB is an approved [de.NBI](https://www.denbi.de) service. Please help us improve by taking our
[short user survey](https://www.surveymonkey.de/r/denbi-service?sc=bigi&tool=aidb).
