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
`https://api.liquid.ai/decisions`). It does all of the work: no LLM is called.

| Missing | Effect |
|---|---|
| Decision API key | Search and ingest return 400. `GET /api/health` → `evaluator` is `unconfigured` |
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
4. `search` ranks **a pool, not just a subtree**, with the decision model (Noul and Score), in batches of
   up to 32 items and 24 KB. The pool is every active item under the selected node, the four
   next-best nodes' items when the route was unsure (below 0.9), and the 20 items in scope
   that share the most words with the request, wherever they are filed. An answer one branch
   over from where the route landed is still found.
5. **A second look settles the answer.** Unless one item wins clearly, the best six are read side
   by side with their answers: which one answers best, and does any. Before it holds, a search
   checks whether two items answer a two-part request between them, and looks once more straight
   through the questions filed in scope. Then `limit` is applied.
6. `ingest` routes a new Q&A through the same descent and stores it as `qa`. When the pick is
   doubtful (below 0.7) **the likely nodes are compared by what they hold**: the items inside
   tell twin nodes apart where their descriptions do not, and a Q&A that fits none is refused.
7. A look that fails or runs out of time costs nothing that was already there: the result before
   it stands.
8. A `trace` lists the route's steps: the coarse map (big trees), the choice with its candidates
   and probabilities (`trace.score` is the chosen probability), and the comparison of a
   doubtful ingest.

Read `abstained`, then the first item and its role:

| field | meaning |
|---|---|
| `abstained: true` | nothing here answers — say "I don't know"; every item is a `reference` |
| `items[0]` | the answer when `abstained` is false (and `items[1]`, when the request asks two things and both are `recommended`). The order is the verdict; neither `score` nor `role` rises down the list |
| `items[].role` | `recommended`: send it as it is · `alternative`: useful, check first · `reference`: related |
| `items[].score` | 0 to 1: how surely that item, sent as it is, answers |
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
| `DECISION_TREE_INIT_*` | — | One-way boot seed for `API_KEY` (fallback `LIQUID_API_KEY`), `BASE_URL`, `MODEL`, `LLM_BASE_URL`, `LLM_TOKEN`, `LLM_MODEL`, `LLM_REASONING_EFFORT` (saved, not used by search or ingest), `SERVER_KEY`. Fills **empty** DB slots only |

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
contradict, the second and last look, the filing comparison, a failed or hanging look falling
back to the result before it, request sizes, and the missing-key error.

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

Measured with Liquid AI `d1.3-ultra` on questions no constant was tuned on, the same ones before
and after. A model wrote them from the items and a second model judged the answers, so read them
as a comparison and not as your accuracy:

| unseen questions | n | 0.11.0 | with its LLM review | now, no LLM |
|---|---:|---:|---:|---:|
| 1,902-node benchmark | 1,142 | 92.3% | 93.3% | **95.4%** |
| a private tree kept by hand (about 250 nodes) | 914 | 83.4% | 83.5% | **93.8%** |
| … of those, the ones nothing filed answers | 216 | 49.1% | 48.6% | **83.3%** |
| four small new trees | 619 | 91.9% | 92.1% | **95.5%** |
| golden `standard` | 141 | 100% | 100% | 97.2% |
| golden `sparse` (the answer often missing) | 141 | 93.6% | 93.6% | **95.7%** |
| Q&As filed in the right node, private tree | 389 | 85.9% | 91.0% | **94.1%** |
| Q&As filed in the right node, benchmark | 453 | 94.0% | 94.0% | **96.0%** |

Things worth knowing before trusting a result:

- **A tidy benchmark hides what a maintained tree does.** In a tree people maintain, a node's
  description does not name everything filed under it, so the answer often sits one node over
  from where the route lands, and a request several nodes could hold looks like it belongs to
  none. Measure on your own tree ([`eval/README.md`](eval/README.md)).
- **Evidence beats a better guess.** Showing each node's filed questions moved the right-node
  rate at 1,902 nodes from 70% to 85% with no extra model call; and the answer is in the
  results 95% of the time once the items that share the request's words are ranked too.
- **Telling look-alikes apart is its own question.** Scored one by one in a crowd, near-twins
  come out nearly equal. Read side by side with their answers they do not, and whether to answer
  at all is judged apart from which one is best.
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
