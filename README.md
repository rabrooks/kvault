# kvault

Shared memory for coding agents. kvault indexes the markdown notes you already keep and gives
Claude Code, pi and opencode a session-start brief and token-budgeted search across every
project. One Rust binary, no daemon, no LLM.

Markdown files on disk are the only source of truth. kvault derives a disposable SQLite index
(FTS5 over heading-level chunks, links, tags) and serves it through a CLI and each agent's
hooks: the Claude Code plugin, a pi extension and an opencode plugin. An MCP adapter is
planned. Every agent reads and writes the same notes, so what one session records, the next
session in any of them sees.

## Status

**0.6.0, beta, in trial use.** Indexing, search, budgeted recall, the session brief, the
Claude Code hooks and skill, session capture, `add`, the query log and `report` all work.
New in 0.6.0: word stems and typo correction in search, several phrasings in one `recall`,
filters on any frontmatter key (`--where`, `kvault fields`), open questions in the brief, a
warning for frontmatter that does not parse, and synonym groups and `aliases:`. The index
schema changed, so the first `kvault index` after upgrading re-parses every note once (a few
seconds for about 800 notes); an older kvault cannot open the upgraded index.
The pi and opencode integrations (`kvault setup pi|opencode`) are new and have been run
end to end only in scripted sessions. The team store (`kvault team`, new in 0.5.0) is tested
against a shared folder and an S3 emulator, not yet against a real bucket.
Two commands are declared but not built, and exit with code 3 saying so: `links` (link
neighbours of a note) and `serve` (an MCP stdio adapter, behind `--features mcp`). Links
are already extracted and used by the brief; there is no link-based ranking yet.

The on-disk index is derived and its schema may change between versions; it migrates on
open, and `rm ~/.local/share/kvault/index.db && kvault index` rebuilds it from the notes at
any time.

## Why

Knowledge for agent work ends up in several places at once: Claude Code auto-memory dirs,
per-project `notes/` folders, reference notes, `CLAUDE.md`. Nothing searches across them, and
the agent only sees what fits in a session-start file. kvault indexes those directories
*in place*, never moves or rewrites a file, and answers "what did we decide about X" in one
command sized to a token budget.

Design principles: markdown is the only truth; index what exists (frontmatter optional);
budgets are tokens, not counts; hooks are fast and silent; no LLM and no daemon in the loop;
ranking is explainable; the core stays small.

## Quick start

Requires Rust 1.95 or newer (`rustup update stable`).

```bash
cargo install kvault          # puts `kvault` on PATH (~/.cargo/bin)
kvault init                   # writes the config, then indexes
kvault status                 # roots found, document counts
kvault recall "something you know is in your notes"
```

`kvault init` always configures Claude Code's memory dirs (`~/.claude/projects/*/memory`)
and adds `~/Projects/*/notes` and `~/Projects/notes` when they exist. Tell it where your
notes are if that is somewhere else, at init or any time after:

```bash
kvault init --notes '~/code/*/notes' --notes ~/Documents/notes   # quote globs
kvault root add ~/work/handbook                                  # later additions
kvault root add '~/vaults/*' --kind reference --weight 0.8
```

`root add` appends to the config without touching what is there and reindexes. Each
project's name is worked out from the path: a `notes` or `docs` directory, or any fixed
name under a glob, belongs to the directory above it (`~/code/app/notes` is project `app`);
anything else is its own project (`~/work/handbook` is `handbook`). `--project-from
parent|dir|none` overrides that.

Then give Claude Code the hooks and the skill. Install the binary first: the plugin only
carries the hook definitions and the skill, and its hooks call `kvault` from `PATH`.

```
/plugin marketplace add rabrooks/kvault
/plugin install kvault@kvault
```

or, for a single session without installing, `claude --plugin-dir <path to a clone of this repo>`.

For pi or opencode, `kvault setup` installs the integration and the skill instead (see
[pi integration](#pi-integration) and [opencode integration](#opencode-integration)):

```bash
kvault setup pi
kvault setup opencode
```

Your notes and queries are never uploaded. The one network request kvault makes is a
once-a-day look at crates.io for a newer release (see [Upgrade notices](#upgrade-notices)),
which one setting turns off. kvault never moves or rewrites your notes: the only files it writes are session notes, notes you `add`,
and the pointer line `add` appends to `MEMORY.md` in a Claude Code memory dir.

To work on kvault itself, clone the repository (`rust-toolchain.toml` pins Rust 1.95, which
`rustup` picks up), then `cargo build --release` and `cargo test`. `cargo install --path .`
installs a build of the clone in place of the released one.

## Configuration

`~/.config/kvault/config.toml` (override with `KVAULT_CONFIG`; index path with `KVAULT_DB`):

```toml
[[roots]]
path = "~/.claude/projects/*/memory"   # globs allowed
kind = "memory"
weight = 1.2
project_from = "claude_slug"

[[roots]]
path = "~/Projects/*/notes"
kind = "notes"
project_from = "parent"

[[roots]]
path = "~/Projects/notes"
kind = "reference"
weight = 0.8

[[roots]]
path = "~/work/handbook"               # a directory that is itself the notes
kind = "notes"
project_from = "dir"                   # project = the directory's own name
demote = ["**/archive/**"]             # the default: these rank a little below their peers
demote_factor = 0.9

[projects.handbook]                    # one project known by several names
aliases = ["work-handbook"]            # e.g. the name its Claude memory slug derives

[capture]
enabled = true                         # session notes on Stop / PreCompact
session_dir = "notes/sessions"         # under the project, when it has a notes dir
fallback_dir = "~/.local/share/kvault/sessions"   # otherwise; indexed automatically

[brief]
budget = 2000
recent_days = 14

[query_log]
enabled = true

[prompt_search]
mode = "shadow"                        # search each prompt and log what it found; "off" to stop

[update_check]
enabled = true                         # once-a-day look for a newer release
```

`kvault init` writes the memory root and whichever of the other two exist, plus any
`--notes` you pass, and runs the first index; `kvault root add <path>` appends one later.
`kind` is `memory`, `notes`, `reference` or `other`. `project_from` names
the project a root's files belong to: `parent` (the directory above, for `<project>/notes`),
`dir` (the root's own name), `claude_slug` (a Claude Code memory dir), or `none`. The
project is what `--project` filters on and how the brief knows which notes are "here";
when two roots name the same project differently, an alias joins them.

## Indexing

`kvault index` is incremental: files whose mtime and size match are skipped without being
read; changed files are hashed with BLAKE3 and re-parsed only if the hash differs. A file that
moves keeps its document id. Deleted files are soft-deleted so a restored file reclaims its id.
A root that is missing on disk is skipped, never treated as a mass delete: its documents are
hidden from every result until the directory is back, which costs nothing. `kvault status`
lists such roots, and `kvault index --prune` drops their rows when they are gone for good.
Git ignore files are not honoured inside roots (they are often inside ignored directories); a
`.kvaultignore` is.

Documents are chunked by heading. Sections over 1,200 tokens split at the best blank line or
rule, never inside a code fence; sections under 40 tokens merge into the next one. Frontmatter is
optional: `title`, `description`, `kind`/`type`, `tags`, `created`, `updated`, `pinned` and
`aliases` are lifted, everything else is kept as filterable metadata. `aliases` (a string or
a list, as in Obsidian) are a note's other names: they are searched with its title, and
`[[an alias]]` links to the note. A block that is not valid YAML (often
an unquoted value containing `: `) is ignored whole and indexed as body text; `kvault index`
names each such file with the line at fault on every run until it is fixed, and `kvault status`
counts them. `[[wikilinks]]`, relative `.md` links,
`- verb [[Target]]` relations, and `- [category] text #tag` observation lines are extracted.

On a corpus of about 630 files: re-hashing everything (`--full`) takes roughly 200 ms, an
unchanged run about 10 ms.

## Searching

The agent writes the query. kvault adds three forms of matching on its own, all
deterministic: word stems (`running` finds "run", `policies` finds "policy"), typo
correction (`kubrenetes` is searched as `kubernetes`), and synonym groups people write down
(see "Synonyms"). The output names each correction and synonym used.

```
kvault search "lambda cold start"            # bare words: any may match, each prefix-matched
kvault search '"cold start" -timeout'        # quoted = phrase, -word excludes
kvault search 'tag:devops symplr'            # inline tag filter; -tag:x excludes
kvault search 'tag:devops'                   # filters alone list matching docs, newest first
kvault search 'lex: title:lambda NEAR(cold start)'   # raw FTS5 syntax passed through
kvault search ... --project vllm --kind memory --path 'research/*' --since 30d
kvault search ... --format cli|json|md|paths|ids --explain --per-chunk -n 20
```

Five streams run independently and are fused by reciprocal rank fusion (k=60): all-terms
FTS (weight 2), any-term FTS, all-terms by stem (a second FTS table holding Snowball
English stems, weight 1), exact title or alias match, and tag match; a sixth, of weight
0.25, ranks notes that hold the query only through a synonym. A note with the literal words
also ranks in the literal streams, so it tends to outrank one that only shares their stems. A query word of five or more letters that matches no
indexed word, not as a prefix and not by its stem, is replaced by the nearest indexed
words (one edit, or two from eight letters; a swap of two letters counts as one) before
any stream runs. Words that exist, quoted words, words with digits or accents, and `lex:`
queries are never corrected, and quoted words and phrases are not stemmed. Exclusions (`-word`, `-tag:x`,
`NOT` inside `lex:`) apply to every stream; a flag from a pasted command (`--release`, `-s`,
`-1`) is searched for, not excluded. A small authority multiplier (0.85–1.15) from the
root weight and `pinned: true` breaks ties, and files matching a root's `demote` globs take a
further ×0.9 inside that band. A `MEMORY.md` index in a memory root never outranks a fact it
points to on a line matching the query. Results are one chunk per document with the other
matching chunks listed as siblings. `--explain` prints each hit's per-stream rank and raw
score, its fused score, and per-stream timings.

### Synonyms

Search matches words, so a note that says "timecard" is not found by "timesheet" unless
someone says the two are the same. Write that down once, in any indexed note whose
frontmatter has `kind: synonyms`; each list item is one group, its members separated by
commas, and other lines are prose for the reader:

```markdown
---
kind: synonyms
---
# Synonyms

- timecard, timesheet, time card
- s3, object storage
- k8s, kubernetes
```

A query word or run of words that names a member (by stem, so `timesheets` counts) is
also searched as the other members, as a phrase for several words. It is expanded only
where the notes use another member more than the word as typed: a word the notes never
use, or use less than its other name. Where they mostly use the typed word, its synonyms
only added notes that share some other word of the query, and on a real corpus pushed
right answers down. Quoted words and `lex:` queries are never expanded, and a word with
a synonym is never taken for a typo. A note that holds a synonym counts as holding the
word when `recall` judges a weak match. The prompt hook applies groups too, which matters
there: no agent rewords the prompt.

Every group applies to every search, whatever project its note belongs to. No groups
ship with kvault. `kvault synonyms` lists them with the note each comes from. A synonyms
note's text is not indexed for search: its word lists would top every result they
expand, and its words would look like words of the notes to typo correction and the
prompt hook. `kvault list --kind synonyms` lists the notes themselves. To share groups with a team, share the note:
`kvault team share notes/synonyms.md --global`.

Measured on a real corpus of about 840 notes with a note of 23 groups, against the same
index without it: single queries kept hit@1 0.88, hit@5 1.00 and MRR 0.94; paraphrase sets
searched together kept hit@1 0.67 and MRR 0.81; no-answer queries stayed quiet as often; and
first wordings wrongly called a weak match fell from 8% to none. The bench's queries were
written in the notes' own words, so it shows that groups do no harm more than what they
find; their use is in a word the notes do not use, a teammate's or the prompt's. Keep
groups to words that really are interchangeable: a broad one such as `bullhorn, ats` ties
a product to every note about its category.

### Frontmatter fields

Any frontmatter key can filter `list`, `search` and `recall`, and `kvault fields` shows which keys and
values exist, so a team can see its vocabulary before filtering on it:

```
kvault fields                                 # every key, with how many documents use it
kvault fields kind                            # each value of `kind`, with counts
kvault fields for --kind question             # who questions are for: nic 6, Nic 1, karl-pm 2
kvault list --where for=nic --where 'status!=dropped' --show for,due
kvault list --where due --json                # one JSON object per document, whole frontmatter
kvault search loyalty --where kind=answer
kvault recall "loyalty api" "store redemptions" --where kind=answer --budget 800
```

`--where key=value` matches a scalar or any element of a list, ignoring case;
`key!=value` passes documents without the key; a bare `key` means the key is set. Nested
keys use dots (`metadata.type`). Repeat `--where` to require every condition. `fields`
counts each value as written, so `nic` and `Nic` show as two rows: that is how two spellings
of one name get noticed. `fields` takes the same `--kind`, `--project`, `--tag`, `--root`,
`--recent` and `--where` filters as `list`.

Hits carry an eight-hex-digit id, a prefix of a BLAKE3 over the file path, heading path and
chunk text, so it is stable until one of those changes and identical boilerplate sections in
different files still get different ids. `kvault get <id>` prints the chunk with line numbers;
`kvault get <path>[:from[:count]]` prints a line window; `--doc` prints the whole file. Paths
are accepted as printed by `search`, absolute, or as any unique suffix. If a file changed
since it was indexed the output is marked `[stale]`.

`kvault bench <queries.jsonl> [--baseline] [-v] [--min-hit5 F]` scores hit@1/3/5, section
hit@5, MRR and latency over a query file (`{"query", "expected": ["path#heading"]}` per line),
optionally against a case-insensitive grep over the same files. `--min-hit5` makes it a CI
gate. `tokens` is the mean size of what `recall` prints for the same queries. A line with
`"expected": []` is a question the corpus has no note for: it is left out of the hit rates
and counted under `quiet` when `recall` finds nothing or calls the match weak; `weak` is the
share of answerable queries wrongly treated that way. On a 38-query bench over the real
corpus: kvault hit@1 0.95, hit@5 1.00, MRR 0.97; grep hit@1 0.37, hit@5 0.87, MRR 0.57.

A line whose `query` is a list is a paraphrase set, several wordings of one question
(`{"query": ["the user's words", "the technical term", "a broader term"], ...}`). Sets are
scored apart from the single queries, in three rows: `together` searches each set as
`recall` searches several phrasings; `first` searches each set's first wording alone, which
is what an agent sending only the user's words gets; `alone` searches every wording alone.
On 12 sets over the real corpus: together hit@1 0.58, hit@5 1.00, MRR 0.76; first hit@1
0.33, hit@5 0.58, MRR 0.46.

## Recall and brief

`kvault recall "<query>"... --budget 1500 [--project P] [--format md|json]` is `search` packed
into a token budget. It is what agents call. Each hit is shown at one of three tiers: a
one-line reference, the reference plus a two-line preview, or the whole chunk. The packer
starts with the top three hits in full and the next seven previewed, then sheds from the
bottom of the ranking (drop reference lines, downgrade previews, downgrade full chunks,
downgrade the remaining previews, and only then drop hits) until the whole output, framing
included, fits. A chunk is shown whole or not at all. The budget applies to the bytes
printed in whichever format was asked for, as measured by the index's token counter; the
output ends with the number of hits omitted (counted up to 200) and the `kvault get` hint.

When none of the top three hits contains much of the query (under 45% of its words and
phrases, weighted so rare ones count more), the note asked for probably does not exist.
`recall` then prints a "Weak match" notice and up to five one-line references instead of
chunks about something else: a few hundred tokens instead of the whole budget. Nothing is
hidden, so an answer worded differently from the query is still listed and one `kvault get`
away. Single-word queries and `lex:` expressions are never treated as weak.

### Several phrasings

Search matches words, not meaning, so a note that says "S3" is not found by "block storage".
An agent can reword a question better than any fixed synonym list, so `recall` takes up to
five phrasings of one question as separate arguments:

```
kvault recall "data in S3 about the billing export" "billing export bucket" "AWS storage invoices"
```

Each phrasing is searched on its own, and the rankings are merged by reciprocal rank fusion
(`1 / (5 + rank)` per phrasing; a smaller constant than inside one search, so the top of
each list decides rather than the long tail every phrasing shares). Notes are keyed by
document, so each appears once, shown as the chunk of the phrasing that ranked it best, and
a note several phrasings rank well rises above one only a single phrasing found. The result
is packed once under the one budget. Phrasings are trimmed, and a repeat of an earlier one
(ignoring case and spacing) is dropped. Arguments that are all single words
(`kvault recall lambda cold start`, unquoted) are one query, not phrasings.

The weak-match check scores each top hit by the mean of its two best shares among the
phrasings, so the match is weak when no top hit holds much of the question in two of its
wordings. The best share alone would let one broad wording, which loosely matches many notes,
vouch for a corpus with no note on the question; the mean of all of them would call a note
weak for holding one wording in full and not its synonyms. A `lex:` phrasing has no share and
is left out. Typo corrections from every phrasing are named once,
in one line. In JSON, `phrasings` lists them and each entry's `found_by` gives the indices of
the phrasings that ranked it in their top 20 (or the one that ranked it best); with one phrasing neither field appears and the output is
unchanged. `kvault search` takes one query: it is for people, who can rerun it.

Shown text is verbatim except for trimming: frontmatter is dropped, trailing whitespace and
runs of blank lines are collapsed. Nothing inside a line is rewritten, so `path:line`
citations and code fences survive. A chunk whose file changed since it was indexed is
marked `[stale]` and shown as a preview at most, never quoted in full.

`kvault brief [--cwd P] [--budget N]` prints the context block the SessionStart hook injects
for a working directory: a count of open questions (see "Open questions"), pinned notes and
rules, notes updated in the last 14 days, and
notes elsewhere that link to or share tags with the project (the `session` tag aside), one
line each with a chunk id. Files the agent already loads at start are left out: `CLAUDE.md`,
`CLAUDE.local.md` and `.claude/CLAUDE.md` up the directory tree (`AGENTS.md`, else
`CLAUDE.md`, for pi and opencode), the global one, and in Claude Code the project's
`MEMORY.md`.
The project is the nearest ancestor directory whose name matches a configured root's
project. The block fits the budget (2000 tokens by default) and stays under 8,000 characters
so Claude Code does not swap it for a file preview; the header line is byte-stable across
runs except the counts and a coarse index age at its end.

## Open questions

A team often has questions only one busy person can answer: a client contact you get ten
minutes with, a PM, a vendor, another team. Whoever is in that meeting should ask everyone's
open questions, not only their own, and the answers should be findable months later. kvault
keeps them as notes, by convention:

| Field | On | Meaning |
|---|---|---|
| `kind: question` | question | the note is an open question (`metadata.type` in a Claude memory root) |
| `for` | both | who can answer it: a person, team or client; one name or a list |
| `due` | question | optional date; past it, the question counts as overdue |
| `status: dropped` | question | the author withdrew it (`status: answered` also closes it) |
| `kind: answer` | answer | the note answers a question |
| `answers` | answer | the question's file, e.g. `acme/2026-12-12-loyalty-api.md` |

**One note per question.** Separate notes rank better (a hit is that question, not a whole
list) and never collide in the team store, where a list several people edit in one week
would have every second share refused.

**An answer is its own note**, never an edit of the question. kvault does not rewrite a
person's notes, and the question may be a teammate's. A question is open until an answer
points at it or its author sets `status`. `answers:` is matched on the file name, ignoring
`.md` and case, so the question's path as `kvault list` prints it, its team store key, and its
bare file name all work. Since `kvault add` names files after titles, two projects can each
have a `rate-limits.md`: an answer closes a question in its own project, or in the project
its `answers:` names as a folder (`proj-a/rate-limits.md`). Quote the question in the answer, so a
search hit on the answer stands on its own. Several answers to one question are fine.

```
printf 'Can the loyalty API return store-level redemptions, or only chain totals?\n\nContext: decides the per-store dashboard.\n' \
  | kvault add --title "Loyalty API store-level redemptions" --kind question --field for=nic --field due=2026-12-20

printf '> Can the loyalty API return store-level redemptions?\n\nStore-level, via the nightly v2 export. Access by January.\n' \
  | kvault add --title "Answer: loyalty API store-level" --kind answer \
      --field answers=loyalty-api-store-level-redemptions.md --field for=nic

kvault fields for --kind question                          # who questions are for, with counts
kvault list --where kind=question --where for=nic --show due
kvault recall "loyalty api store level" --where kind=answer
```

`--field key=value` adds any frontmatter key to a note; repeat a key for a list
(`--field for=nic --field for=karl`). Share questions and answers with `kvault team share`
like any other note, so the whole team sees them.

The brief counts the open questions of the project (its own notes, the team store's notes
for it, and notes with no project), so a question cannot sit unseen:

```
Open questions: 4 for nic (oldest 41 days, 1 overdue), 1 for karl-pm. List: `kvault list --where kind=question --show for,due`
```

Names are grouped ignoring case; the three largest groups are named and the rest summed. A
team copy of your own question counts once, as your note says, even after you edit it. With
none open, the line is left out; when the budget is tight it is the last line cut. That
`list` also shows answered questions; `kvault fields for` shows spelling variants (`nic`,
`Nic`) to clean up. No reminders are sent: that would need a daemon. For pings, run
`kvault list --where kind=question --json` from cron.

If a team needs neither searchable answers nor agents raising questions, a shared doc is
the simpler tool.

## Claude Code integration

The repository is also a Claude Code plugin (`hooks/hooks.json`, `skills/kvault/SKILL.md`,
`.claude-plugin/plugin.json`) and its own single-plugin marketplace
(`.claude-plugin/marketplace.json`). With the binary on `PATH`, install it as shown in the
quick start, run one session with `claude --plugin-dir <clone>`, or copy the four hook
entries into `~/.claude/settings.json` and the skill directory into `~/.claude/skills/`.
The hooks:

| Event | Command | What it does |
|---|---|---|
| `SessionStart` (`startup`, `clear`, `compact`; not `resume` or `fork`) | `kvault hook session-start` | incremental index, then injects `kvault brief` for the session's `cwd` as `additionalContext`; logs the brief |
| `UserPromptSubmit` (runs in the background) | `kvault hook prompt` | searches the prompt across every project and logs what it would have added; adds nothing to the context (`[prompt_search]`) |
| `Stop` | `kvault hook stop` | writes or rewrites the session note, indexes it; logs which listed notes the session used |
| `PreCompact` | `kvault hook pre-compact` | same as Stop, so a compaction never loses the note |

Hooks read Claude Code's JSON on stdin, print JSON on stdout and always exit 0. A failure
prints `{}` and appends one line to `~/.local/state/kvault/hooks.log` (`KVAULT_LOG`
overrides), so a week of use can be audited with one `cat`. Stop and `PreCompact` make no
LLM calls and read about 1 MB of the transcript: the first 128 KB and the last 896 KB. (The
start is read further, up to 4 MB, only when the first prompt alone is larger than that, as
with a pasted image.) In a session longer than that, files touched in the unread middle stay
listed from the note's earlier versions.

The session note is `<project>/notes/sessions/<date>-<session8>.md`, one file per session
rewritten on every stop, where `<project>` is the nearest ancestor of `cwd` with a `.git`.
When the project has no `notes/` dir, or has one that no configured root covers (kvault
does not write into directories it does not index), it goes to `[capture] fallback_dir`
(default `~/.local/share/kvault/sessions/<project>/`). Each project directory there is indexed
without being configured, as an `other` root named for the project. The note carries
`kind: session`, the first prompt (its first line is the title, so the brief's recent
list reads as a log), the last assistant message, and the files the
transcript shows were read or edited. In the title, the prompt and the response,
`<private>…</private>` spans are dropped and credentials (PEM blocks, `Bearer x`, AWS,
GitHub, Slack, OpenAI, Anthropic and Google key prefixes, and values assigned to names
ending in `key`, `token`, `secret` or `password`) are replaced with `[redacted]`. The
list is short on purpose: treat it as a safety net, not a guarantee. Promoting a session note into a
durable note is the agent's job, through the skill and `kvault add`.

```
kvault add --title T [--kind decision|fact|howto|note] [--tags a,b] [--project P | --root DIR] [--file F]
```

writes `<slug>.md` with frontmatter into the project's notes root (the memory root when
that is the only one; `--root` to choose) and indexes it. The body comes from `--file` or
stdin. An existing file is replaced only when `--expected-hash` matches the BLAKE3 of its
current bytes (a prefix of eight or more hex digits is enough). `add` prints that hash
when it writes, and when it refuses to replace a note of the same title; a file whose
title differs (two titles can make the same file name) is never offered for replacement.
A new file is created only if its path is still free, so two agents cannot overwrite each
other unknowingly. In a Claude Code memory root the file uses that
loader's `name`/`description`/`metadata.type` frontmatter and a pointer line is appended to
`MEMORY.md`.

## pi integration

```bash
kvault setup pi                 # writes the extension and the skill
kvault setup pi --uninstall     # removes them (the skill stays while opencode uses it)
```

`setup` writes two files, both built into the binary:

- `~/.pi/agent/extensions/kvault.ts` (under `PI_CODING_AGENT_DIR` when that is set), a
  small extension that passes pi's events to `kvault hook … --harness pi`.
- `~/.agents/skills/kvault/SKILL.md`, the same skill the Claude Code plugin carries.
  pi reads `~/.agents/skills`, and so does opencode. kvault does not write to
  `~/.claude/skills`: Claude Code gets the skill from its plugin.

Each file is marked as written by `setup`. `setup` replaces or removes only marked files
unless given `--force`. Run it again after upgrading the binary: the extension carries the
binary's version, and the session-start notice says when the two differ. Start a new pi
session, or `/reload` one, to load the extension. `KVAULT_BIN` points the extension at a
binary that is not on `PATH`.

| pi event | What the extension does |
|---|---|
| `session_start` (not `resume` or `fork`, and not a `reload` of a session that has started) | fetches the brief in the background |
| first `before_agent_start` after that | adds the brief as a hidden message, kept in the session file, so resuming the session keeps it |
| `session_compact` | fetches the brief again, for the next prompt |
| `agent_settled`, `session_before_compact`, `session_shutdown` | `kvault hook stop` / `pre-compact` with the session file, which writes the session note as for Claude Code |

kvault reads pi's session file directly. A pi session file can hold several branches,
and kvault reads every record in file order, so prompts and files from an abandoned
branch are included. pi's tools take paths relative to the session's working directory;
the note lists them against the project like Claude Code's. pi sets `PI_SESSION_ID` in
the shells it runs, which ties `recall` and `search` calls to the session for the query log.

## opencode integration

```bash
kvault setup opencode               # writes the plugin and the skill
kvault setup opencode --uninstall   # removes them (the skill stays while pi uses it)
```

`setup` writes `plugins/kvault.ts` in opencode's global config directory
(`OPENCODE_CONFIG_DIR`, else `$XDG_CONFIG_HOME/opencode`, else `~/.config/opencode`). It
also writes the skill to `~/.agents/skills/kvault`, as for pi. opencode also reads
`~/.claude/skills`, but kvault writes no second copy, which opencode would load twice. The
same marking, `--force` and upgrade notice rules apply as for pi. Restart opencode to load
the plugin.

One plugin file serves both opencode lines: V2 (2.x) calls its `setup()` and V1 (1.18.29
or later) its `server()`.

| | V2 | V1 |
|---|---|---|
| brief | `context` hook: added to the system instructions of every agent-loop model call | `experimental.chat.system.transform`, likewise; it also reaches the title-generation call, which V1 does not tell apart |
| session note | `session.execution.succeeded`, `session.compaction.started` | `session.idle` event, `experimental.session.compacting` |
| session id in shells | `OPENCODE_SESSION_ID`, set by opencode | `OPENCODE_SESSION_ID`, set by the plugin's `shell.env` hook |

The brief is fetched once per session and process, then reused, so the system prompt
stays the same from call to call. Because it is never written into the session, a
compaction cannot drop it. A session that already has history when opencode starts gets
its brief logged with `source: reload`. Subagent sessions, which have a parent, get no
brief and no note.

opencode keeps its transcripts in its own database, so kvault does not read them. The
plugin reads the session's messages through opencode's API and pipes them to
`kvault hook stop --harness opencode`. It sends at most 400 messages: the first prompt
and the latest ones. Each message's text is cut to 8,000 characters, and only the tool
arguments kvault reads (paths, commands, patch text) are sent. Files named in a patch
(`apply_patch`, `patch`) count as edited.

### Query log

`~/.local/state/kvault/queries.jsonl` (`KVAULT_QUERY_LOG` overrides; beside the index when
`KVAULT_DB` is set) gets one JSON line per event, each stamped with the kvault version:

| Line | Written by | Holds |
|---|---|---|
| `query` | `search`, `recall` | the query, working directory, session, results shown, time taken; for `recall` also tokens printed, the share of the query found and whether the reply was a weak match. A `recall` of several phrasings keeps the first in `query`, all of them in `phrasings`, and on each result `found_by`, the indices of the phrasings that found it |
| `brief` | `SessionStart` hook | session, project, tokens, the notes listed (each marked `known` when a file the agent loads at start names it), index size |
| `session` | first Stop or `PreCompact` of a session | that the session completed a turn |
| `prompt` | `UserPromptSubmit` hook | a search of the user's prompt, in shadow (nothing is added to the agent's context): the prompt's length but not its text, the words searched, the top hits with their project and share of the words found, and which would have been added. A hit passes when it ranks in the top 3, has 70% of the words, and neither the brief nor a loaded file already names it. Slash commands, prompts of fewer than three content words, and prompts with fewer than two indexed words are skipped |
| `use` | Stop, `PreCompact` | a note a query, the brief or a prompt search listed that the session then used: fetched with `kvault get`, read by a file tool, named in a shell command that does more than write to it, or named in the assistant's text. Writing a note is not using it. For a brief note, `prior` says when the session could have found it anyway: `pointed` (a loaded `CLAUDE.md`, `AGENTS.md` or `MEMORY.md` names it or its directory) or `seen` (a prompt or a non-kvault tool's output named it before its first use). A note from a `recall` of several phrasings carries the query's `found_by` |

It is the record of whether retrieval is helping. Nothing leaves the machine;
`[query_log] enabled = false` turns it off.

`kvault report [--since 7d] [--json]` summarises it: sessions given a brief, sessions that
searched, queries with a result used, sessions that used a note only the brief named (and,
apart, those whose brief notes something else had named too), weak
matches, tokens and latency, prompt searches (how many would have added a note, how many
from another project, and how many of those notes the session used anyway), recalls that
sent several phrasings and whether the notes then used were found by the first phrasing
alone, by several, or only by a later one (the extra phrasings earn their cost by the last
count), hook errors. The summary holds counts and rates only (no
query text, paths or project names), so it can be sent to someone else as it is, and
`--json` makes several people's reports easy to pool. `kvault report --full` prints the
log lines themselves, which do contain query text and file paths: read it before sharing.

### Upgrade notices

The plugin updates through Claude Code; the binary updates only when you run
`cargo install kvault`. The `SessionStart` hook tells you when they need attention, in a
`systemMessage` you see and the model does not:

- **Plugin newer than the binary.** The hook reads the plugin's `plugin.json` (from
  `CLAUDE_PLUGIN_ROOT`) and says so every session until the binary is upgraded, since the
  plugin's hooks may need the newer binary. No network; hooks copied into
  `settings.json` by hand skip it.
- **A newer release on crates.io.** Shown once per release, and in `kvault status` after
  that.

No hook waits on the network. The hook reads a cached answer (`latest-release.json`
beside the hook log); when that is a day old it marks it checked and starts a detached
`kvault update-check --quiet`, then returns. That child runs one `curl` of the crate's
sparse-index file (`https://index.crates.io/kv/au/kvault`) with a 3-second timeout and a
generic user agent; nothing about you, your notes or your queries is sent. Offline, or
without `curl`, there is simply no notice. Other commands never touch the network:
`kvault status` reads the cache, and `kvault update-check` asks crates.io when you run it.

`[update_check] enabled = false` or `KVAULT_NO_UPDATE_CHECK=1` turns the release check
off. The plugin check stays on: it costs one small file read.

## Team store

**New in 0.5.0.** A team shares notes through one store: an S3-compatible
bucket (AWS S3, R2, MinIO, GCS interop) or a shared directory. Each person's kvault keeps a
local mirror of it, indexed as roots of kind `team`, so search and the brief never wait on
the network.

```toml
[team]
bucket = "acme-kvault"            # S3; or: backend = "dir", path = "/mnt/shared/kvault"
prefix = "kvault"                 # optional: several stores in one bucket
# region = "eu-west-1"            # else AWS_REGION, then the profile's region, then us-east-1
# endpoint = "https://<id>.r2.cloudflarestorage.com"   # non-AWS stores
# profile = "work"                # else AWS_PROFILE, then the default chain
# mirror = "~/kvault-team"        # default: team/ beside the index database
```

Credentials come from `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`/`AWS_SESSION_TOKEN`,
then the profile's keys in `~/.aws/credentials`, then `aws configure export-credentials`
(which covers SSO and the rest of what the AWS CLI can resolve). kvault needs `s3:ListBucket`,
`s3:GetObject`, `s3:PutObject` and `s3:DeleteObject` on the prefix; turn on bucket
versioning to keep history.

Each session start runs a sync in the background, at most once every 10 minutes; the session
does not wait for it, so it sees the mirror as the previous sync left it. Failures (an
expired SSO login, say) go to the hook log. Turn it off with `sync_on_start = false`.

When you share a note, you would otherwise find it twice, as your own note and as the team
copy. Search and the brief hide the team copy while its text matches your note's. Once you
edit your note, both show until you share it again.

```
kvault team sync                         fetch new and changed notes, drop deleted ones
kvault team share <id|path> --propose    print the key and exact text; upload nothing
kvault team share <id|path> [--project P | --global]   upload
kvault team unshare <id|path|key>        remove from the store
```

Notes are stored as `<project>/<file>.md`, or `_global/<file>.md` for every project, and are
stamped with `author`, `source_project` and `shared_at`. Sharing is a person's decision. The
skill tells agents to propose only notes a teammate would reuse (decisions with their why,
costly gotchas, how-tos for shared infrastructure), to show the key and text from
`--propose`, and to upload only after you say yes to that note. In Claude Code the skill
pre-approves `kvault team share --propose` but not `kvault team share` or `unshare`, so an
upload always asks for permission first. pi and opencode have no such prompt; there the
rule rests on the skill text. Before uploading, kvault
refuses a note that looks like it holds a credential (cloud keys, tokens, private keys).
Every write is conditional on the version the mirror last saw. If someone else changed or
added that key first, the write is refused: run `kvault team sync`, read their version,
and share again.

## CLI

```
kvault init [--notes PATH]...                write config, index
kvault root add <path> [--kind K]            add a directory to the config, index
kvault index [--full] [--root P] [--prune]   incremental reindex
kvault search <q> [--project P] [--tag T] [--where K=V] [--path G] [--since 30d] [--explain]
kvault recall <q>... --budget N [--project P] [--where K=V]   search packed to a token budget (agents call this);
                                             2-3 phrasings of one question as separate args
kvault get <id|path>[:from[:count]]          print a chunk or line window
kvault brief [--cwd P] [--budget N]          what the SessionStart hook injects
kvault add --title T [--kind K] [--tags a,b] [--field K=V]   write a note and index it
kvault list [--where K=V] [--show K,K] [--json]   indexed documents, newest first
kvault fields [key] [--kind K] [--where K=V] frontmatter keys, or one key's values, with counts
kvault synonyms                              synonym groups, with the note each comes from
kvault status                                version, roots, counts, absent roots, bad frontmatter, index age
kvault update-check [--quiet]                ask crates.io now for a newer release
kvault report [--since 7d] [--json|--full]   what the query log says about a period
kvault bench <queries.jsonl> [--baseline]    retrieval quality over a query file
kvault team sync|share|unshare               the shared team store (see "Team store")
kvault setup pi|opencode [--uninstall]       install the pi extension or opencode plugin, and the skill
kvault hook session-start|stop|pre-compact   agent hook entry points (--harness claude|pi|opencode)
kvault links / serve                         not built yet (exit 3)
```

## License

MIT
