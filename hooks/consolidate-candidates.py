#!/usr/bin/env python3
"""Print candidate memory clusters for consolidation review.

Stdlib only, read-only: fetches /console/data (memories + pairwise cosine
edges the server already computes) and groups memories connected by edges
>= the threshold into clusters. The output is meant for an in-session
review (e.g. an end-of-session review): a human-approved reviewer decides
keep / supersede (archive) / merge per cluster and applies changes via the
mem0ri4n MCP memory tool. This script never modifies anything.

Exit codes: 0 with JSON on stdout; 1 with one line on stderr when the
server is unreachable (callers should skip consolidation silently).
"""

import argparse
import json
import os
import sys
import urllib.request

MEM0RI4N_URL = os.environ.get("MEM0RI4N_URL", "http://127.0.0.1:3000/mcp")


def mem0ri4n_headers():
    """JSON content type, plus x-api-key when MEM0RI4N_KEY is set (the key
    decides the scope on the server). No header at all when unset."""
    h = {"Content-Type": "application/json"}
    key = os.environ.get("MEM0RI4N_KEY", "")
    if key:
        h["x-api-key"] = key
    return h


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument(
        "--threshold",
        type=float,
        default=0.85,
        help="minimum pairwise cosine for a cluster edge (default 0.85, "
        "chosen from measurements on a sample store as the highest value that still surfaces "
        "real duplicates without union-find mega-clusters; the server only "
        "reports edges >= 0.68)",
    )
    ap.add_argument(
        "--url",
        default=None,
        help="server base URL; a trailing /mcp is stripped, so the .mcp.json "
        "URL can be passed as-is (default derives from MEM0RI4N_URL)",
    )
    args = ap.parse_args()

    base = (args.url or MEM0RI4N_URL).rsplit("/mcp", 1)[0].rstrip("/")
    try:
        req = urllib.request.Request(base + "/console/data", headers=mem0ri4n_headers())
        with urllib.request.urlopen(req, timeout=30) as resp:
            data = json.load(resp)
    except Exception as e:  # noqa: BLE001 - single clear line for the caller
        print(f"mem0ri4n server unreachable at {base}: {e}", file=sys.stderr)
        return 1

    memories = data["memories"]

    # Union-find over qualifying edges.
    parent = list(range(len(memories)))

    def find(x: int) -> int:
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x

    edges = []
    for i, j, sim in data["edges"]:
        if sim >= args.threshold:
            parent[find(i)] = find(j)
            edges.append((i, j, sim))

    members: dict[int, list[int]] = {}
    for i, j, _ in edges:
        for k in (i, j):
            members.setdefault(find(k), [])
    for k in range(len(memories)):
        root = find(k)
        if root in members and k not in members[root]:
            members[root].append(k)

    clusters = []
    for idxs in members.values():
        idxs.sort()
        idx_set = set(idxs)
        clusters.append(
            {
                "edges": [
                    {"a": memories[i]["id"], "b": memories[j]["id"], "similarity": s}
                    for i, j, s in edges
                    if i in idx_set and j in idx_set
                ],
                "memories": [
                    {
                        "id": memories[k]["id"],
                        "category": memories[k]["category"],
                        "created_at": memories[k]["created_at"],
                        "tags": memories[k]["tags"],
                        "content": memories[k]["content"],
                    }
                    for k in idxs
                ],
            }
        )
    # Biggest clusters first: they are the ones most worth reviewing.
    clusters.sort(key=lambda c: len(c["memories"]), reverse=True)

    print(
        json.dumps(
            {
                "threshold": args.threshold,
                "total_memories": len(memories),
                "cluster_count": len(clusters),
                "clusters": clusters,
            },
            indent=2,
            ensure_ascii=False,
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
