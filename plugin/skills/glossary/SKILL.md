---
name: glossary
description: Write and maintain typed relations between glossary terms (W3C SKOS) in a markdown repo, with cited evidence that mem0ri4n okf-check verifies. Use when adding or migrating a glossary term, stating that one term is a kind, part or relative of another, reviewing glossary evidence, or when okf-check reports a stale, unstamped or unreviewed relation.
---

# Glossary relations

You write markdown; `mem0ri4n okf-check` parses and checks it. Needs the
`mem0ri4n` binary on `PATH` (`mem0ri4n --version`).

## Write a term

```md
### Bicycle

A vehicle with two wheels driven by pedals.

- id: bicycle
- altLabel: Bike
- broaderGeneric: vehicle
- related: pedal
```

- Pick the id once (`[a-z0-9][a-z0-9-]*`); never change it. Rename the
  heading instead.
- One value per field line. Targets are ids, never labels.
- `altLabel` only for a true synonym. A word people misuse, or a distinct
  thing with a similar name, goes to `scopeNote`.
- Choose the narrowest relation the evidence supports: `broaderGeneric`
  (kind of), `broaderPartitive` (part of), `broaderInstantial` (instance
  of), plain `broader` when the kind is unclear, `related` for any other
  link. `narrower*` forms are allowed. One kind of `broader` per pair.
- A relation the evidence does not settle is held, not written. Add it as
  a plain bullet under `## Held` in the evidence file, with the reason:
  `- bicycle broaderGeneric toy: sources disagree`. Never put a held
  relation in the evidence table.

## Back each relation with evidence

The evidence file sits next to the glossary: `glossary.md` has
`glossary.evidence.md`.

```md
---
type: GlossaryEvidence
---
# Glossary evidence

| subject | predicate | object | source | lines | hash | reviewed |
|---|---|---|---|---|---|---|
| bicycle | broaderGeneric | vehicle | docs/vehicles.md | 12-13 | | |
| bicycle | related | pedal | https://example.org/bicycle | | | |
```

1. Research the term group before writing: read the sources the repo
   already has, then outside sources when the repo is silent or old.
2. Add one row per supporting fragment. `source` is a file tracked by git
   (not the glossary or this file) or a URL. `lines` is 1-based and counts
   the frontmatter. Leave `hash` and `reviewed` empty. Commit or `git add`
   new source files first.
3. Run `mem0ri4n okf-check --repo <repo> --glossary <file> --stamp
   --format text`. It fills the empty hashes of valid rows.
4. Review each relation: open every cited fragment and read both entries.
   If they support exactly this relation, copy the relation's `review
   digest` from the report into the `reviewed` cell of each of its rows.
   If they do not, fix the relation or the rows and run step 3 again.
5. Run the check again without `--stamp`. Done when it reports no errors
   and every relation you touched is `confirmed` (or `external`, when only
   URLs support it).

## When the check reports a problem

- `moved`: the cited text is unchanged but sits on other lines. The
  relation stays confirmed; `--stamp` writes the new line numbers.
- `stale`: the cited text changed. Read the new text. If it still
  supports the relation, set the row's `lines`, clear its `hash` and
  `reviewed`, and go back to step 3, then review again at step 4. If it no
  longer does, change or remove the relation. Never type a hash by hand.
- `review_required`: an entry's text, a scope note, the relation or a
  fragment changed after the review, or two rows carry different digests.
  Repeat step 4.
- `unsupported`: no evidence row. Add one, hold the relation, or remove it.
- An error (exit code 6): fix the glossary or evidence row it names.
- Exit code 0 does not mean every relation is confirmed; read the status
  counts.
