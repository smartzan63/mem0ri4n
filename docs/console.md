# Console

The server serves a web page at `/console`. Sign in with an API key in its
form (`POST /console/login`); a `?key=` in the address is not accepted.
The form sets an HttpOnly, SameSite=Strict cookie on `/console` for one
year. The server has no TLS of its own: run it behind an HTTPS reverse
proxy across any untrusted network (see the README). When the proxy sends
`X-Forwarded-Proto: https`, the cookie is also `Secure`.

- One graph of tag circles. A tag counts the memories and file sections
  that carry it; its colour mixes the memory colour with the section
  colour by the share of sections. A tag lists its memories and sections
  together; a section opens its file's sections in line order.
- "show" filters what is counted: all repos, one repo, or memories only.
- With no scope chosen, the page shows every scope the key can read and
  says so in the tooltip of an "i" icon after the scopes button (no icon
  when there is nothing to say).
- Search ranks memories and file sections together, as the MCP `search`
  tool does with `source: "all"`; each hit says which it is.
- Personal / team switch: the team server is a second mem0ri4n whose
  address and key you enter once in the page (kept in the browser). The
  page calls it directly, so the team server must list the page's origin in
  `MEM0RI4N_CONSOLE_ORIGINS` (comma list; empty, the default, sends no CORS
  headers). "Both" shows the two servers side by side, never one ranking;
  the tiles and the store follow the switch. A switch returns the graph
  to the top level and empties the search box. Sign out, the theme and the
  team server form sit in the settings menu at the top right. Sign out ends
  the personal session only; the team address and key stay until "forget".
- Feed, one memory's detail, the size and time of every request.
- The store lists "today", "all" and, when the selection has file
  sections, "last indexed": the 200 sections with the newest `indexed_at`
  (a section keeps its time when a run finds it unchanged, and sections
  carry no run id, so this stands in for "the last run"). Each list pages
  50 at a time; `console/api/feed` takes `page`, or `offset` and `limit`
  (at most 200).
