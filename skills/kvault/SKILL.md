---
name: kvault
description: Search and save long-term notes and memories across projects. Use before answering "what did we decide", "have I seen this before", or "where is X documented", and to save a durable decision.
allowed-tools: Bash(kvault recall *), Bash(kvault search *), Bash(kvault get *), Bash(kvault add *), Bash(kvault list *), Bash(kvault fields *), Bash(kvault fields), Bash(kvault synonyms), Bash(kvault index *), Bash(kvault index), Bash(kvault status), Bash(kvault brief *), Bash(kvault team sync *), Bash(kvault team sync), Bash(kvault team share --propose *)
---

# kvault

Markdown notes on disk, indexed in place. The session brief you were given at start
is the passive view; these commands are the active one.

## Search before claiming ignorance

```
kvault recall "<user's words>" "<technical term>" "<broader term>" --budget 1500 [--project <p>]
```

Search matches words, not meaning: a note that says "S3" is not found by "block
storage" unless someone wrote the two down as synonyms (`kvault synonyms` lists
them). Do not count on it: rewording is your job. Always send 2 to 3 phrasings of the
question as separate arguments: the user's own words, the technical term or name the
note would use, and a broader term. For "I think we have data in S3 about the
billing export":

```
kvault recall "data in S3 about the billing export" "billing export bucket" "AWS storage invoices"
```

They are searched together under one budget: each note is listed once, and a note
that several phrasings find ranks higher. Keep each phrasing short and on the one
question; a single phrasing still works. Within a phrasing:

- bare words match any, prefix-matched: `lambda cold start`
- quotes make a phrase, `-word` excludes: `"cold start" -timeout`
  (flags in a pasted command, `--release` or `-s`, are searched for, not excluded)
- `tag:devops` filters; `tag:x` alone lists tagged notes newest first
- `--budget` is tokens of output; 600 for a quick check, 1500 by default, 3000 when
  the answer is probably long

kvault matches word stems and corrects typos on its own. A line "Searched for X in place
of Y" names a correction; "Also searched for X (a synonym of Y)" names a synonym group
used. If the correction is wrong, search again with the word in quotes, which is never
corrected or expanded.

A reply that starts with "Weak match" means no note contains much of your phrasings
and only references are listed. Usually there is no note on it: say so, or try once
more with the note's likely vocabulary. If a listed title looks right, `kvault get` it.

Each hit shows an id, a path with line numbers, and either the chunk or a preview.
`kvault search <q> --explain` shows why a hit ranked where it did when results look
wrong.

## Read before quoting

```
kvault get <id>                 the chunk, with line numbers
kvault get <path>:<from>:<n>    a line window
kvault get <path> --doc         the whole file
```

A `[stale]` mark means the file changed since it was indexed: read it, do not quote
the preview. Cite `path:line` in answers.

## Save what should outlive the session

```
kvault add --title "<topic>" --kind decision|fact|howto|note [--tags a,b] [--project <p>] --file body.md
printf '%s\n' "<body>" | kvault add --title "<topic>" --kind decision
```

Writes `<slug>.md` into the project's notes root (the memory root when that is the
only one) and indexes it. One note per topic: to update, `kvault get` it, then run
`add` with the same title and `--expected-hash <blake3>`. `add` prints the blake3
when it writes, and again when it refuses to replace a note of the same title; a
mismatch means someone else wrote first, so read again. If `add` says the file name
is taken by a different note, pick a more specific title. Save decisions with the why; facts and how-tos as
one line of claim then detail. Session notes (`kind: session`) are written
automatically on every stop; promote anything durable out of them with `add`, do
not edit them.

## Teach it the team's words

When a search missed a note because it used another name for the thing (the user says
"timesheet", the notes say "timecard"), propose writing that down so the next search,
and the prompt hook, find it without rewording:

- Two words or phrases the team uses interchangeably: a synonym group, one list item
  in a note with `kind: synonyms` frontmatter (`- timecard, timesheet, time card`).
  Run `kvault synonyms` first: add the line to an existing synonyms note rather than
  starting another, and do not repeat a group already there.
- One note known by another name (a project codename, an old title): an `aliases:` list
  in that note's frontmatter.

Show the user the exact line and the file, and write it only after they say yes. Keep
groups to words that really mean the same thing: a product and its category (`bullhorn,
ats`) ties the product to every note about the category. Then run `kvault index`.

## Questions only a person can answer

When the work is blocked on something only a person can settle (a client's requirement,
a PM's call, a vendor's limit), check first whether it was already asked:

```
kvault recall "<the question>" "<its technical term>" --where kind=answer
kvault list --where kind=question --show for,due
```

If an answer exists, use it and cite it. If the question is already open, tell the user
it is waiting on that person; do not raise it again. Otherwise propose a question note:
show the user the title, who it is `for`, and the text, and write it only after they say
yes. Run `kvault fields for --kind question` first and reuse a name already there rather
than a new spelling of it.

```
printf '%s\n' "<the question, one line>" "" "Context: <what it decides, links>" \
  | kvault add --title "<the question, short>" --kind question --field for=<who> [--field due=YYYY-MM-DD]
```

One question per note. When the user relays an answer, write it as a new note; never edit
the question, which may be a teammate's:

```
printf '%s\n' "> <the question>" "" "<the answer>" \
  | kvault add --title "Answer: <topic>" --kind answer --field answers=<question file name> --field for=<who>
```

The brief's "Open questions" line counts what is still open. With a team store, propose
sharing a question or answer as below; the same yes-per-note rule applies.

## Propose sharing with the team

Only when the user's config has a `[team]` table (`kvault team sync` errors otherwise).
Notes under a `team` root were shared by a person; their `author` says who.

Propose a share when a note would save a teammate the same work: a decision with its why,
a gotcha that cost real time, a how-to for shared infrastructure. Do not propose personal
preferences, session notes, half-finished plans, or anything with customer data, names of
private individuals, or credentials. Propose once, at a natural stopping point, not for
every note.

```
kvault team share --propose <id|path> [--project <p> | --global]
```

`--propose` comes first and uploads nothing: it prints the key (`<project>/<file>.md`) and
the exact text that would go up. Show the user the key and a one-line summary of why, and
ask. Share only after the user says yes in this conversation, by running the same command
without `--propose`. Never share or `unshare` on your own judgment. A yes covers that one
note only. `--global` is for notes useful in every project; ask before using it.

If the share is refused because the note may hold a secret, tell the user which line and
let them edit it; do not rewrite it to get past the check. If it is refused because the
key changed in the team store, run `kvault team sync`, read the team version with
`kvault get`, and tell the user what differs before proposing again.

## Housekeeping

- `kvault index` after bulk edits outside Claude Code; hooks run it otherwise.
- `kvault list --project <p> --recent 7` to see what changed lately.
- `kvault fields <key>` lists the values a frontmatter key holds (`kvault fields kind`,
  `kvault fields for`). Run it before `--where key=value` on `list`, `search` or
  `recall`, so you filter on a value that exists rather than a guess.
- `kvault status` when results look empty.
- `kvault team sync` when a teammate says they just shared something; sessions
  otherwise sync in the background at start.
