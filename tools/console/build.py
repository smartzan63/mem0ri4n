#!/usr/bin/env python3
"""Build a self-contained mem0ri4n console page from a mem0ri4n.db snapshot.

Reads memories + embeddings from SQLite, computes pairwise cosine
similarity edges, and splices the JSON into template.html. The output is
one static HTML file.

Usage:
  python3 build.py --scope home --out console.html
  python3 build.py --scope home --out console.html --date 2026-07-06

--scope is required: a snapshot holds exactly one scope, so one project's
memories never land in a page built for another.
"""
import argparse
import datetime
import json
import math
import os
import sqlite3
import struct

EDGE_MIN = 0.740  # nomic-embed-text space; mirrors CONSOLE_EDGE_MIN in src/server.rs

def parse_args():
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=os.path.expanduser("~/.local/share/mem0ri4n/mem0ri4n.db"))
    ap.add_argument("--out", required=True)
    ap.add_argument("--scope", required=True, help="the one scope to snapshot")
    ap.add_argument(
        "--date", default=datetime.date.today().isoformat(), help="snapshot day (YYYY-MM-DD)"
    )
    return ap.parse_args()

def cos(a, b):
    dot = sum(x * y for x, y in zip(a, b))
    na = math.sqrt(sum(x * x for x in a))
    nb = math.sqrt(sum(x * x for x in b))
    return dot / (na * nb) if na and nb else 0.0

def load_memories(db_path, day, scope):
    db = sqlite3.connect(db_path)
    db.row_factory = sqlite3.Row
    rows = db.execute(
        "SELECT id, content, category, tags, metadata, embedding, created_at "
        "FROM memories WHERE scope = ? ORDER BY created_at", (scope,)).fetchall()
    mems, vecs = [], []
    for r in rows:
        emb = r["embedding"]
        vecs.append(struct.unpack(f"<{len(emb)//4}f", emb) if emb else None)
        mems.append({
            "id": r["id"], "content": r["content"], "category": r["category"],
            "tags": json.loads(r["tags"]) if r["tags"] else [],
            "metadata": json.loads(r["metadata"]) if r["metadata"] else {},
            "created_at": r["created_at"],
            "today": r["created_at"][:10] == day,
        })
    edges = []
    for i in range(len(vecs)):
        for j in range(i + 1, len(vecs)):
            if vecs[i] and vecs[j]:
                s = cos(vecs[i], vecs[j])
                if s >= EDGE_MIN:
                    edges.append([i, j, round(s, 3)])
    return mems, edges

def main():
    args = parse_args()
    mems, edges = load_memories(args.db, args.date, args.scope)
    data = json.dumps({
        "memories": mems, "edges": edges, "date": args.date, "scope": args.scope,
    }, ensure_ascii=False)
    tpl_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "template.html")
    with open(tpl_path, encoding="utf-8") as f:
        tpl = f.read()
    assert "__DATA__" in tpl, "template.html lost its __DATA__ placeholder"
    with open(args.out, "w", encoding="utf-8") as f:
        f.write(tpl.replace("__DATA__", data))
    print(
        f"wrote {args.out}: scope {args.scope!r}, {len(mems)} memories,"
        f" {len(edges)} edges >= {EDGE_MIN}"
    )

if __name__ == "__main__":
    main()
