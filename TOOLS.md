# TOOLS.md — the built-in tool and interaction shapes

The companion to FRONTEND.md for the interpretation layer: what a
frontend does with a **specific** tool's `tool_result.details` cargo,
and with the interaction templates the built-in askers use. FRONTEND.md
owns the mechanics — frames, streams, the event vocabulary, the generic
`tool_result` / `interaction_request` contract; this doc owns the
shapes keyed by `tool_result.name` and `interaction_request.ui_type`.

The rule both docs share (FRONTEND.md §6): **dispatch on the name,
degrade to generic rendering when the shape is absent or unknown** —
structure never gates function, `content` always renders on its own.
`details` is derived presentation cargo — structure only, never prose;
the human-readable story lives in `content`, which stays the faithful
copy of what the model saw. The split is pi's model (ruled 2026-09):
**the model sees `content` and nothing else** — tools pre-format what
the model reads, and `details` is bookkeeping for the frontend and
hooks; providers never serialize it.

## `tool_result.details` by tool name

Today's producers — `read`, `write`, and `python` emit no cargo
except the overflow-spill shape below (their `content` is the whole
story); unknown names have no cargo by definition.

### `edit`

The unified diff of the applied edit batch, plus per-edit outcomes.

```json
{
  "diff": {
    "first_changed_line": 2,
    "hunks": [{
      "old_start": 1, "old_lines": 3,
      "new_start": 1, "new_lines": 3,
      "lines": [
        { "kind": "context", "text": "alpha" },
        { "kind": "removed", "text": "beta" },
        { "kind": "added",   "text": "BETA" },
        { "kind": "context", "text": "gamma" }
      ]
    }]
  },
  "outcomes": [{ "index": 0, "applied": true }]
}
```

- `hunks[].lines[].kind` is `context` | `removed` | `added`; render as
  a diff view. `first_changed_line` is 1-based, for scroll-to.
- `outcomes[i].applied` is per edit in the order the call listed them
  — a partial application (some `false`) means the rest are reported
  by index: the model fixes and resends only the failed ones, and a
  renderer marks exactly those. A rejected outcome also carries
  `reason` (the same string `content` reports for that edit; absent
  when applied).

### `skill`

The invocation's identity and target — a frontend renders the skill
(name, description) and the path read without parsing `content`.
Present on every success (the file read and the directory listing).
The model-facing `content` starts after the skill file's frontmatter
(discovery metadata, already in the catalog) and ends with the
base-directory footer — the same shape a user-side `<skill>` tag
expansion appends.

```json
{
  "name": "commit",
  "description": "Create a well-formed commit …",
  "rel_path": "reference/verbs.md",
  "base_dir": "C:/work/proj/.agents/skills/commit"
}
```

- `rel_path` is the requested path within the skill (`SKILL.md` by
  default); `base_dir` is the skill's absolute base.

### `bash`

Cargo only when output was truncated and spilled; a clean or small
run has none.

```json
{
  "truncated": true,
  "output_lines": 200,
  "total_lines": 5403,
  "omitted_lines": 5203,
  "total_bytes": 190112,
  "spill_path": "C:\\Users\\…\\AppData\\Local\\Temp\\tabit-bash-…"
}
```

`content` carries both ends of the output (the middle is omitted);
`spill_path` names the temp file
holding the full output — link or open it, the frontend reads the file
itself. A failed command has **no** cargo: the exit code rides the
internally-tagged status (`{"status":"failed","exit_code":n}`) and the
prose (already in
`content`) names it; signal kills have no code at all.

### `python`

Cargo only when output was truncated and spilled: the same keys as
`bash` (`truncated`, `output_lines`, `total_lines`, `omitted_lines`,
`total_bytes`, `spill_path`, with a `tabit-python-…` spill file).
`content` carries stdout, a separated `--- stderr ---` section when
present, and the change-set outcome (`Applied N changes.`, a user note,
or the denial reason).

The core `python` tool runs a Python-subset script through the sibling
`m-python` worker: `mode` is `code` (payload is source) or `file`
(payload is a script path, relative to the session cwd). The worker
reads the host read-only, stages writes under the workspace, and the
tool authorizes the whole staged change set all-or-none — any static
policy deny aborts it without a card; when every path is statically
allowed no card is shown; otherwise one `native:select_one` card carries
the change tree as a read-only `display` block (`Apply`/`Deny`, optional
note). Auto-allowed leaves are labelled and auto-allowed-only groups
start collapsed. Host application follows the plan order (deletes
deepest-first, mkdirs shallowest-first, then writes) with no rollback
pretence. The sibling worker is resolved at registration; when absent
the tool is not mounted. `sys.argv` holds only the script basename
(Monty 1.7.0 has no host-supplied script arguments).

### `subagent`

The child-session facts of one delegation, on the completed arm.

```json
{
  "id": "ferret",
  "child_id": "0192uuidv7child",
  "outcome": "completed"
}
```

- `id` is the parked child's **friendly id** — the `followup` tool's
  address — when the completed child stayed parked for follow-ups,
  `null` when it was not parked.
- `child_id` is the child's **session id** — the same value that
  stamps the child's whole event stream and that its `session_opened`
  announce carries as `id`. The result is the post-hoc half of the
  pairing; the announce is the streaming half:
- **The pairing.** The child's `session_opened` carries `parent`
  (the spawning session) and `parent_call` (the spawning tool call's
  `internal_call_id`) — so the announce, which fires at child boot
  before any run, pairs the child with the exact open `tool_call`
  event the frontend already holds. Exact under concurrent subagent
  calls, where arrival order cannot disambiguate. The aborted/failed
  arms return error text with no cargo — the announce already made
  the link, so nothing is lost.

## Interaction templates

`tabit-protocol::templates` owns the names and payload schemas; they
are prebuilt asks, not core types — the core's interaction vocabulary
is routing only (`id`, `ui_type`, opaque payload; FRONTEND.md §8 owns
the frame-pair mechanics and the closing rule). Three widgets cover
the native surface (the select pair from 2026-09; tree selection joins
in protocol v29):

- `native:select_one` — given multiple choices, select exactly one,
  with optional free text. Request `{ title, body, options: [{ label,
  description? }], free_text, display? }`, answer `{ selected: [label],
  text? }`.
  **The permission gate's Allow/Block card is this template with its
  own labels (plus free text — the block reason).**
- `native:select_any` — given multiple choices, select zero or more,
  with optional free text. Request `{ title, body, options: [{ label,
  description? }], free_text, display? }`, answer `{ selected: [label,
  ...], text? }` (0..n). With zero options given this is the free-text
  ask (the deleted `ask_user` tool was this template's reference
  consumer; extensions ask through the same templates).
- `native:tree_select` — an ordered forest of labeled nodes with
  optional detail on the card and every node. Optional detail is absent
  or a string, never null. Request `{ title, detail?, roots, selected
  }`; answer `{ selected }`. Nodes are tagged
  unions: `{ kind: "leaf", id, label, detail? }` or `{ kind: "group",
  id, label, detail?, children }`. Roots and group children are
  nonempty, ids are nonempty and unique per card, and selected ids
  must exist.

The select pair shares the one `SelectAnswer` shape: `selected` echoes the chosen
labels (exactly one for `select_one`), `text` carries the free-text
answer when invited. A `free_text` answer is delivered to the model
when present (a denial reason shapes the retry), not just logged.

Both select cards accept an optional read-only `display` block
(`native:select_one` and `native:select_any` alike, including the
zero-option note shape): `{ kind: "tree", roots }` with the same
`TreeNode` structure as `native:tree_select`. Its data never enters the
answer; it is presentation only and its node ids are never selection
ranges. The card is one vertical cursor: ↑ from the first option enters
the tree's last visible row, ↓ from its last row returns to the first
option, ←/→ fold or walk the hierarchy, space folds a group in the tree,
and enter in the tree returns to the choices without answering. Folding
is frontend-local; all groups start expanded unless named in the
optional `collapsed` group-id list (`{ kind: "tree", roots, collapsed? }`),
which the producer sets for auto-allowed-only branches. Absent display
stays absent; `null`, an unknown kind, an unknown field, an empty forest,
a malformed node, or a collapsed id that names a leaf/unknown node is
malformed and rejects the card (fail closed) rather than silently
dropping the block. A select card's answer shape is identical with or
without a display.

Tree selection uses **ranges**: a leaf id selects that leaf; a group id
selects every descendant leaf, never an independently selectable group
object. Multiple roots are legal, duplicate and ancestor/descendant
ranges are idempotent, and an empty selection is valid. The request's
`selected` is the initial range set; the answer uses the same
vocabulary. Frontends derive group checked/indeterminate/unchecked
state, toggle groups only as a bulk edit of their leaves, and may
compress fully selected groups in answers. Producers accept expanded
or overlapping ranges and expand their union. Unknown ids, empty
groups, and duplicate node ids are malformed, not silently ignored.
The UI owns expansion and navigation; persistence, authorization, and
what initial selection means belong to the producer. Print mode renders
the same forest with node ids and accepts space-separated leaf/group
ranges on one line. Empty input preserves the initial selection, `-`
or `[]` clears it, and an unknown id produces the fail-closed empty
answer. A JSON array such as `["-"]` or `["path with spaces"]` makes
ids containing whitespace or the clear-all spelling unambiguous.

The built-in permission gate (`tabit-gate`, pi-sanity's policy) asks
through `native:select_one` with its own labels — `Allow` / `Block`
plus free text (the block reason rides the skip the model sees). A
dismissed or unanswerable card is a block, never a silent run; see
AGENTS.md's crate list for the policy's scope.

The same write-path resolver also serves extension
`authorize_modifications` requests (extension protocol v7). Direct tool
gates keep their existing whole-call aggregation; extension batches
receive one decision per requested location. Static allow/deny applies
per path. With an approval channel, the ask subset uses
`native:tree_select`: all ask paths start selected, selected paths
become allow, and unselected or malformed-answer paths deny. Without
one, ask paths deny with an explicit reason. Relative paths resolve
against the session cwd, and a disabled gate is an explicit allow-all
policy in both paths.

`ui_type` namespaces: `native:*` renders in every conforming
frontend; `ext:<id>:*` types arrive with extensions. Unknown types:
report, don't swallow — surface a notice, never fabricate an answer
(the same rule FRONTEND.md §2 states for unknown events).
