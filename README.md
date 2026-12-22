# decision-tree

<p align="center">
  <img src="static/og.png" alt="decision-tree — a model carries the context down the tree to find and file knowledge" width="880">
</p>

<div align="center">

https://github.com/user-attachments/assets/85b0df13-49e1-4200-88c3-2a42012d7ee3

</div>

People do not pick folders. A model carries the context down a tree and finds or files knowledge.

One Rust process (Axum + SQLite/WAL) that stores Q&A in a taxonomy and reaches it by
model-driven tree descent. **Search and ingest are the same descent.**

## Run

```bash
cargo run --release      # from the repo root
# UI    http://127.0.0.1:8768            (forest)
#        http://127.0.0.1:8768/products  (that child as the page root)
# Docs  http://127.0.0.1:8768/docs      (spec: /api/openapi.json)
```

Default paths are relative (`data/db.sqlite3`, `data/seed.json`, `static/`), so the repo root
must be the working directory. The bundled seed is fictional: 604 categories, 1,312 items,
max depth 10.

A decision-model API key is required (default: Liquid AI `d1.3-ultra` at
`https://api.liquid.ai/decisions`). The LLM reviewer is optional.

| Missing | Effect |
|---|---|
| Decision API key | Search and ingest return 400. `GET /api/health` → `evaluator` is `unconfigured` |
| LLM base, token, or model | The decision model's pick always stands. A failed or slow LLM call does the same |
| Login password | Open mode: every endpoint is reachable without a token |

## How it works

1. Knowledge lives in a taxonomy tree. `/` is the forest; `/products` (then
   `/products/products_stock`, …) makes that child the page root. Search and ingest
   stay inside it. Settings and keys do not.
2. Routing is **one decision-model choice over the walk's menu** — no level-by-level guessing, so no
   choice is made blind to the rest of the tree and one wrong level cannot lose the leaf.
   The menu is every node in scope while one choice can name them (the evaluator takes 255 options,
   so up to 254 nodes and 74 KB of menu text), in tree order. A bigger tree gets a
   **coarse map** first — one decision-model choice over the deepest level that still fits, whose best
   branches are opened whole — plus **BM25** matches over every node's text and the
   questions filed under it. A pick whose branch did not fit is walked into. `__none__`
   abstains (a `root` scope abstains for "outside this root") — on a search only when it
   is more likely than not; a `start_node` walk stays in that subtree and cannot.
3. **A node shows what is filed under it.** On a search, each node in the menu ends with
   the questions already filed there that share the request's words. A description says
   what a node is meant to hold; the questions show what it does hold. That one line of
   evidence moved the right-node rate on a 1,902-node tree from 70% to 85%.
4. **The LLM fills the decision model's gaps instead of replacing it.** When an LLM base URL, token, and
   model are all set, it reviews only the picks the decision model is unsure of (chosen probability below
   0.8), reading the same menu the decision model chose from. Confident picks never wait for it.
5. `search` ranks **a pool, not just a subtree**, with the decision model (Noul and Score), in batches of
   up to 32 items and 24 KB, then keeps `limit`. The pool is every active item under the
   selected node, the two next-best nodes' items when the route was unsure (below 0.9),
   and the 20 items in scope that share the most words with the request, wherever they
   are filed. An answer one branch over from where the route landed is still found.
   `ingest` routes a new Q&A through the same descent and stores it as `qa`.
6. A `trace` lists the steps: the coarse map (big trees), the choice with its candidates
   and probabilities (`trace.score` is the chosen probability), and an `llm review` when
   the pick was unsure. An LLM-reviewed route leaves `trace.score` null; it does not
   write `1.0`.

Read a search result by role, never by `items[0]`:

| field | meaning |
|---|---|
| `items[].role` | `recommended` ≥ 0.85 · `alternative` ≥ 0.55 · else `reference` |
| `abstained: true` | the best item scores below 0.80 — say "I don't know"; every item is a `reference` |
| `leaf_id: null` | outside the tree: the route refused and no item answers (`abstained` is true) |

## API in 30 seconds

```bash
curl -s localhost:8768/api/run -H 'content-type: application/json' \
  -d '{"mode":"search","query":"my parcel is stuck at customs"}'

# same search, but only under the products subtree
curl -s localhost:8768/api/run -H 'content-type: application/json' \
  -d '{"mode":"search","query":"out of stock","root":"products"}'

# ingest files a draft and returns its item_id; publishing is a second, explicit call
curl -s localhost:8768/api/run -H 'content-type: application/json' \
  -d '{"mode":"ingest","question":"...","answer":"..."}'
```

`mode` is `search` or `ingest` only. A draft is stored with `status=draft` and stays out of
search until you re-send it with `auto_publish: true`, or drop it with
`DELETE /api/items/{id}`. Full contract: [`docs/api.md`](docs/api.md) or `/api/openapi.json`.

## Configuration

Environment variables carry deployment paths only. Runtime settings (keys, branding)
live in SQLite and are changed through `PATCH /api/settings`.

| Variable | Default | Purpose |
|---|---|---|
| `PORT` | `8768` | Listen port |
| `DECISION_TREE_BIND` | `127.0.0.1` | Any non-loopback value requires a login password (see below) |
| `DECISION_TREE_ALLOW_OPEN` | — | `1` allows a public bind without a login password. Understand the risk first |
| `DECISION_TREE_DB` | `data/db.sqlite3` | SQLite file |
| `DECISION_TREE_SEED` | `data/seed.json` | Seed used on first boot and by `POST /api/seed` |
| `DECISION_TREE_STATIC_DIR` | `static` | UI + `openapi.json` |
| `DECISION_TREE_SECRET_KEY_FILE` / `DECISION_TREE_SECRET_KEY` | — | Material for encrypting stored secrets; otherwise a `0600` sibling `.decision-tree.key` is created |
| `DECISION_TREE_RUN_TIMEOUT_SECS` | `120` | Deadline for one search or ingest |
| `DECISION_TREE_LOG_QUERIES` | on | `0` leaves the request text out of the per-run log line (see [`SECURITY.md`](SECURITY.md)) |
| `DECISION_TREE_INIT_*` | — | One-way boot seed for `API_KEY` (fallback `LIQUID_API_KEY`), `BASE_URL`, `MODEL`, `LLM_BASE_URL`, `LLM_TOKEN`, `LLM_MODEL`, `LLM_REASONING_EFFORT`, `SERVER_KEY`. Fills **empty** DB slots only |

## Deploying

Binding anything other than loopback without a login password is refused at startup, because
open mode lets any caller claim the password and reset the database:

```bash
DECISION_TREE_BIND=0.0.0.0 DECISION_TREE_INIT_SERVER_KEY=<6+ chars> cargo run --release
```

`POST /api/seed` deletes every category and item. Never point it at a live database.
The bundled `Dockerfile` follows the same rules: non-root user, `ca-certificates` installed
so outbound TLS verifies against the system trust store, and `SIGTERM` (`docker stop`) drains
in-flight runs the same way Ctrl-C does. More in [`AGENTS.md`](AGENTS.md#deployment-safety).

## Status

`cargo fmt --check`, `cargo test --locked`, and
`cargo clippy --all-targets --locked -- -D warnings` run in CI. They cover the HTTP
contract, scripted-evaluator descent, taxonomy validation, secret handling, and the
startup guards.

The UI and `/docs` make no external requests: no CDN, no web fonts, no analytics.
CI does not call the live decision API. Scripted tests cover routing, descent, the option order sent to the
evaluator, the ranking pool (subtree, runners-up, word matches), a refusal the items
contradict, the missing-key error, and an LLM failure falling back to decision-model routing.

Known gaps are tracked in [`AGENTS.md`](AGENTS.md#known-gaps). Read them before trusting a result.

## Evaluation

Two Korean datasets, one runner. It runs in-process through `engine::execute` — no server
started, nothing written to the working tree's database.

| dataset | tree | items | cases |
|---|---|---:|---:|
| [`eval/`](eval/README.md) golden set, hand-labelled | 8 domains, 219 nodes (fits one decision-model choice) | 669 | 525 |
| [`eval/large`](eval/large/README.md) synthetic, judge-checked | 33 domains, 1,902 nodes | 14,870 | 3,860 |

```bash
cargo run --release --example eval -- validate --strict        # dataset check, no key needed
cargo run --release --example eval -- run --router both --variant all
cargo run --release --example eval -- run --eval-dir eval/large --variant full \
    --router both --sample 1500 --seed final
```

Measured with Liquid AI `d1.3-ultra` (calibrated thresholds `HOLD_BELOW=0.80`, `RECOMMENDED=0.85`, `ALTERNATIVE=0.55`):

| dataset | E2E | answerable | unanswerable abstain | Hit@1 |
|---|---:|---:|---:|---:|
| Golden `standard` (444 searches) | **98.9%** | 98.9% | 98.5% | 99.2% |
| Golden `sparse` (444 searches, 264 unanswerable) | **89.4%** | 98.3% | 83.3% | 98.9% |
| `eval/large` `full` (189 sampled searches) | **94.2%** | 94.6% | 90.9% | 96.4% |

Things worth knowing before trusting a result:

- **A tidy benchmark hides what a maintained tree does.** In a tree people maintain, a node's
  description does not name everything filed under it, so the answer often sits one node over
  from where the route lands, and a request several nodes could hold looks like it belongs to
  none. Measure on your own tree ([`eval/README.md`](eval/README.md)).
- **Evidence beats a better guess.** Showing each node's filed questions moved the right-node
  rate at 1,902 nodes from 70% to 85% with no extra model call; and the answer is in the
  results 95% of the time once the items that share the request's words are ranked too.
- **The LLM is worth most where a filing is at stake.** On a search it now changes little,
  because the pool already reaches the answer when the route is one node off. On an ingest
  the node is the result. It must see the whole menu: given only the top candidates it
  repeats the decision model's mistakes.
- **Compare runs of the same model and day.** Scores move when an upstream model release
  changes; compare builds with paired runs (`compare`).
- **Read relative numbers on `eval/large`.** Its domains overlap by design and its labels are
  strict, so absolute accuracy is understated; the paired comparisons are what to trust.

Method, metrics, and the history of each change: [`eval/README.md`](eval/README.md),
[`eval/results/README.md`](eval/results/README.md).


## Documents

| File | Contents |
|---|---|
| [`AGENTS.md`](AGENTS.md) | Operating manual for agents and contributors — start here |
| [`docs/api.md`](docs/api.md) | HTTP contract |
| [`static/openapi.json`](static/openapi.json) | Machine-readable contract (hand-maintained) |
| [`eval/README.md`](eval/README.md) | Golden-set evaluation: dataset, runner, measured results |
| [`.agents/skills/bootstrap/SKILL.md`](.agents/skills/bootstrap/SKILL.md) | Building a taxonomy from raw data |

## Security

Report key or auth bugs privately — see [`SECURITY.md`](SECURITY.md).

## License

MIT — [`LICENSE`](LICENSE). Copyright (c) 2026 lee-lou2 &lt;lee@lou2.kr&gt;.
