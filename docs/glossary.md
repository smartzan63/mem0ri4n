# Glossary relations (`okf-check`)

A glossary in a markdown repo can state typed relations between its terms,
using the W3C SKOS vocabulary. Markdown stays the only store: `okf-check`
reads the glossary, checks it against the SKOS rules and checks the evidence
behind each relation. It needs no server, key, database or network.

```sh
mem0ri4n okf-check --repo ./docs --glossary glossary.md --format text
mem0ri4n okf-check --repo ./docs --glossary glossary.md --term bicycle --depth 2 --format mermaid
mem0ri4n okf-check --repo ./docs --glossary glossary.md --stamp
mem0ri4n okf-check --repo ./docs --glossary glossary.md --ref HEAD
```

## Entry format

A term is a level-3 heading, a definition paragraph, and a list of fields.

```md
### Bicycle

A vehicle with two wheels driven by pedals.

- id: bicycle
- altLabel: Bike
- broaderGeneric: vehicle
- related: pedal
- source: `facts.md` > Bicycles
```

- The heading is the `prefLabel`. It is for display and can change.
- `id` is the stable identity: `[a-z0-9][a-z0-9-]*`, at most 64 characters,
  unique across all glossaries of one run. Relations always name ids, so a
  renamed heading changes nothing else.
- The definition is the first paragraph under the heading.
- One value per field line. Repeat a field for more values.
- A level-3 heading with none of the fields below is reported as
  `unmigrated` and skipped, whatever other bullets it has. Headings inside
  code fences are not terms.

Fields:

| Field | SKOS meaning |
|---|---|
| `id` | concept identity (not SKOS) |
| `altLabel` | alternative label: a true synonym |
| `hiddenLabel` | a misspelling or search-only form |
| `scopeNote` | what the term does not cover, or a usage warning |
| `source` | free-text pointer to where the term comes from (not SKOS) |
| `broader`, `narrower` | direct hierarchy, kind unspecified |
| `broaderGeneric`, `narrowerGeneric` | kind-of (ISO 25964) |
| `broaderPartitive`, `narrowerPartitive` | part-of (ISO 25964) |
| `broaderInstantial`, `narrowerInstantial` | instance-of (ISO 25964) |
| `related` | association, symmetric |

`A narrower B` is stored as `B broader A`; `related` is stored once per pair.
An `avoid` field or an `_Avoid_:` line gets a warning: a real synonym
becomes `altLabel`, a warning about a word becomes `scopeNote`.

## Checks

Errors (exit code 6):

- `missing-id`, `multiple-id`, `bad-id`, `duplicate-id`, `missing-definition`, `empty-field`, `empty-label`.
- `unknown-target`: a relation names an id no term has. There is no fuzzy match.
- `self-relation`.
- `hierarchy-cycle`: a `broader` chain of any kind returns to its start.
  SKOS allows cycles; this profile does not.
- `related-hierarchy-clash`: SKOS S27. Two terms are `related` while one is
  broader than the other through the hierarchy, directly or through a chain.
- `label-clash`: SKOS S13. One term uses the same label as two of
  `prefLabel`, `altLabel`, `hiddenLabel`.
- `evidence-table`: an evidence file without a table whose header is
  exactly the seven columns below, or a table header that is close but
  not exact.
- `evidence-row`, `evidence-orphan`, `evidence-review-mismatch`, `unreadable`, `unknown-term`, `ambiguous-term`.
- `self-citation`: a row cites a glossary or evidence file. Cite the
  source the term comes from.

Warnings: `unmigrated`, `avoid-field`, `unknown-field`, `duplicate-relation`,
`shared-label` (one label names two terms), `overlapping-hierarchy` (two
kinds of `broader` on one pair), `evidence-type`.

## Evidence

Each glossary `<name>.md` has an optional evidence file `<name>.evidence.md`
next to it. It holds one table; each row cites one fragment for one relation.

```md
---
type: GlossaryEvidence
---
# Glossary evidence

| subject | predicate | object | source | lines | hash | reviewed |
|---|---|---|---|---|---|---|
| bicycle | broaderGeneric | vehicle | facts.md | 5 | 3b1f09c2d4e5a6b7 | 9c0d1e2f3a4b5c6d |
| bicycle | related | pedal | facts.md | 5-6 | | |
| bicycle | related | pedal | https://example.org/bicycle | | | |
```

- `source` is a repo-relative path of a file tracked by git, or an
  `http(s)` URL. Untracked and git-ignored files, anything under `.git`,
  and symlinks are `missing` and never hashed. `lines` is `N` or `N-M`,
  1-based, counting frontmatter.
- Rows may leave out the outer pipes. The table ends at a blank line.
- A row may state the relation in either direction (`narrower`, swapped
  `related`); it is matched to the canonical relation.
- Several rows for one relation are several fragments. Every local fragment
  must be fresh for the relation to be confirmed.
- `okf-check` warns when the frontmatter lacks `type: GlossaryEvidence`.
  The indexer does not treat this type specially yet.
- The hash values in the example above are placeholders.

Fragment hash: SHA-256 of `okf-ev2\n`, the heading path in force at the
first cited line as JSON (`[[1,"Facts"],[2,"Bicycles"]]`, ATX and setext
headings), a newline, then each cited line with trailing whitespace removed
and a newline. The first 16 hex characters are kept. The heading path makes
the same sentence under another heading a different fragment.

Fragment states:

| State | Meaning |
|---|---|
| `fresh` | the cited lines hash to the recorded hash |
| `unstamped` | no hash recorded yet |
| `moved` | the same text under the same headings is now at exactly one other range; the report names it and `--stamp` writes it to `lines` |
| `stale` | the hash matches nowhere |
| `missing` | the file or the range is not there, is a symlink, or is not UTF-8 |
| `external` | a URL: not hash-checked |

The review digest binds a review to what was reviewed: the relation, the
prose of both entries (every line under the heading outside fences and
fields) and their scope notes, and every fragment's source and hash. Line
numbers are left out, so a fragment that only moved keeps its review.
Labels are left out, so renaming a heading needs no new review. The report prints it once every local fragment has a hash.
Record it in the `reviewed` cell after judging that the fragments support
the relation. If any of those inputs changes, the relation needs a new
review. The digest proves that nothing changed since it was recorded, not
that someone read the fragments.

Relation status, first match wins:

| Status | Condition |
|---|---|
| `unsupported` | no evidence row |
| `stale` | a fragment is `stale` or `missing` (exit code 7 when there is no error) |
| `unstamped` | a fragment has no hash |
| `unreviewed` | no `reviewed` digest |
| `review_required` | the `reviewed` digest differs from the current one |
| `external` | reviewed, but every fragment is a URL |
| `confirmed` | reviewed and every local fragment fresh |

The check never changes a recorded hash. `--stamp` fills empty hash cells
and rewrites `lines` of `moved` fragments, in the working tree, only on
rows without errors. It changes
nothing else in the file: other lines, line endings and the file mode stay.
A row with two conflicting `reviewed` digests is never `confirmed`.

## Options

- `--glossary <file>`: repo-relative, repeatable. Ids are shared across files.
- `--ref <ref>`: read every file from that commit instead of the working
  tree. Use it in CI and to compare with what the index saw.
- `--term <id or label>`, `--depth <n>` (default 1): limit concepts and
  relations to these terms and their neighbours. A label must match one
  term, ignoring case. A path through the graph is not a relation between
  its ends. The summary and the exit code still cover the whole glossary.
- `--format json|text|mermaid` (default `json`). Mermaid draws confirmed
  relations as solid lines and the rest as dotted lines with their status.
- Working-tree mode reads regular files inside the repo only; a symlink is
  `missing`.
