# mem0ri4n console

One-page snapshot visualization of a mem0ri4n database: an Obsidian-style
similarity graph over the memories, plus a filterable card feed of the
store itself.

Sections: stats strip, memory graph (nodes = memories, color = category,
edges = pairwise embedding cosine with a threshold slider, click for
detail + nearest neighbors), and the memory store feed. The live page can
switch to a team server. Its top level is one graph
of tag circles that count memories and file sections together, coloured
by the share of sections; a repo filter replaces the repo squares and the
folder levels (docs/DECISIONS.md).

Bubbles come from TAGS, not embeddings. In a store of short notes the
embeddings separate subjects poorly: a random pair of memories is about as
similar as two memories on unrelated subjects, so cosine alone is mostly
noise at this level. Tags do separate them. The server builds tf-idf vectors over tags carried by at least
CONSOLE_TAG_MIN_DF memories, then merges by average linkage while the score
stays above CONSOLE_TAG_FLOOR. There is deliberately no target bubble count:
merging to a fixed number is what previously put unrelated topics in one
bubble. Memories whose every tag is too rare to link anything get a "needs
tagging" bubble rather than being attached to whichever cluster is nearest.

Those tag bubbles are the LEAF level, and there are a couple of hundred of
them, which is more than a reader can take in at once. So the server groups
them again into at most CONSOLE_TOP_MAX top-level bubbles, and the page has
three views: top-level bubbles, the topics inside one of them, and one topic
opened as the memory graph. One click or one zoom notch moves one level.

The top level IS merged to reach a cap, which the leaf level refuses to do,
and the difference matters: a parent never fuses anything. Two unrelated
topics that end up sharing a parent are still two separate bubbles the moment
it is opened, and the panel lists what is inside. Merging is bounded on both
sides: best-first by average linkage, and no parent may hold more than a
derived number of children, because unconstrained best-first merging is
rich-get-richer and one parent otherwise swallows a third of the store.

Build:

```bash
python3 build.py --db /path/to/mem0ri4n.db --scope me --out console.html
python3 build.py --db /path/to/mem0ri4n.db --scope me --out console.html --date 2026-01-31
```

`--db` defaults to `~/.local/share/mem0ri4n/mem0ri4n.db` (the server's own
default is `./mem0ri4n.db`, so pass the path the server uses); the snapshot
day defaults to today. The output is fully self-contained (inline data, no
external requests), so it can be opened locally or hosted as a static
page.

The same template is served live by the server at `/console`, which fills
it from `/console/data` instead of inlining a snapshot.

Testing tip: browsers guess the charset when a server omits it; the
template carries `<meta charset="utf-8">`, keep it.
