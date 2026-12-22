# AGENTS.md — decision-tree

Read this before changing anything. It is the only document you need to decide
*what* to fix, *where* to put it, and *what must not break*.

HTTP details live in [`docs/api.md`](docs/api.md) and [`static/openapi.json`](static/openapi.json).

## What this is

A hierarchical knowledge service. One Rust process serves the HTTP API and the web UI.
There are two operations, and they are the same descent:

- `search` — walk the tree with the full context, rank the items under the selected node
  together with the items that share the request's words, then read the best few side by
  side to settle which one answers and whether any does.
- `ingest` — walk the same tree, compare the likely nodes by what they hold when the pick is
  doubtful, then draft or publish a Q&A there.

There is no `classify` mode; `search` already returns `leaf_id` and `path`.
There is no Python. The port is 8768.

The UI path `/products` (and `/products/products_stock`, …) is a **virtual root**.
Each segment must be a direct child of the previous node. Search and ingest then walk
only that subtree. Settings, login, and API keys stay project-wide.

## Run and verify

```bash
cargo run --release                              # repo root, http://127.0.0.1:8768
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt
# harness self-check, no key, no cost: scripted evaluator must route and file 100%
cargo run --release --example eval -- run --mock oracle --router both --variant all
cargo run --release --example eval -- run --eval-dir eval/large --variant full --mock oracle --router both --sample 300
```

Two datasets: `eval/` (golden, 219 nodes — fits one decision-model choice) and `eval/large` (1,902 nodes,
synthetic). A routing change has to be measured on both: the golden tree never exercises
the coarse map, the recall menu, or the zoom. Both are tidy by construction. A tree people
actually maintain is not, and the golden set's 99% told nothing about it: measure against
your own tree and requests too (`eval/README.md`, "내 트리로 평가하기"). Two runs of the same
build differ by up to a point, so read a change as a paired comparison (`compare`), never as
two headline numbers.

Working directory must be the repo root: `DECISION_TREE_DB`, `DECISION_TREE_SEED`, and
`DECISION_TREE_STATIC_DIR` default to relative paths. If `/docs` 404s or the UI looks stale,
an old binary owns the port — `lsof -iTCP:8768`, kill it, run again.

Changes to descent, ranking, or abstain must come with a test in `src/engine.rs`
using `DecisionClient::script_choices`. Changes to routes must update `static/openapi.json`
and `docs/api.md` in the same commit; a test asserts the path set matches the router.

## Data flow

```
POST /api/run {mode: search|ingest, root?}
  → search asked before against the same store and settings generation → cached result
  → search: engine::asks_several, one small call beside everything up to step 1
  → engine::flat_route   the walk's menu + __none__, one decision-model choice
        menu = every node in scope when one choice can name them (≤ 254 nodes, ≤ 74 KB)
             = else engine::recall_menu: a coarse decision-model choice over the deepest tree level
               that fits, its best branches opened whole, plus BM25 matches (src/recall.rs)
        each node also shows the questions already filed under it that share the
        request's words (engine::filed_hints)
  → search only: `__none__` below 0.5 is not a refusal, the best node is the pick
  → a pick whose subtree was cut from the menu → the walk repeats inside that pick
  → leaf or __none__
  → search: pool = that subtree
                 + the four runners-up when the pick was < 0.9
                 + the 20 items in scope that share the most words with the request
        1. rank the pool with Noul/Score, one item at a time
           (items ON the chosen node win near-ties against the rest — the walk already
           picked that level of specificity; `LEVEL_BONUS` in `src/engine.rs`)
           best ≥ 0.95 and 0.15 ahead → that is the answer
           (several things asked → Looker::read_whole: its role from the second look)
        2. else Looker::settle: the best six side by side → their order, answer or hold
        3. about to hold → both at once
           Looker::answered_between: two things asked → two items that answer one
           each, or one that surely answers one of them (leads as an `alternative`)
           Looker::look_again: pick straight from the filed questions, rank what it
           finds, settle once more at a higher line
        answered, and the route was < 0.8 or said __none__ → land on the answer's node
  → ingest: pick < 0.7 → file_compare: the likely nodes by what they hold → node or refusal
            upsert as draft, or publish when auto_publish is true
  a look (2, 3, file_compare) that fails or outlasts a tenth of the run deadline
  leaves the result before it
```

The route is **one decision-model choice** (`flat_route`):

- The menu is **every node in the scope** whenever one choice can name them, so a perfect
  evaluator always sees the right node and a request may arrive in any script. `__none__`
  competes at a forest walk ("nothing fits"). A `root` scope walks the root's children *as*
  the forest, so it has `__none__` too: `leaf_id: null` there means "outside this root".
  A walk with a `start_node` (or a childless `root`) has no terminal: the start node itself
  is a candidate, and picking a parent is how the walk stays there.
- The options go out **in tree order with `__none__` last**. The evaluator leans toward the
  option it reads first, and a JSON object is sorted by key unless `serde_json` is built
  with `preserve_order` — which put `__none__` ahead of every lowercase id until 0.11. A
  test fails if that feature is dropped.
- **A node shows what is filed under it.** `engine::word_matches` takes the 20 active items
  in the walk's scope that share the most words with the request (BM25 over question and
  answer, `src/recall.rs`), and each node's label ends with the questions of its own
  matches (`이미 있는 질문: …`, three a node, 80 characters each, 6 KB a menu). A
  description says what a node is meant to hold; the questions show what it does hold.
  Right node on the 1,902-node benchmark: 69.5% without them, 84.9% with (decision model alone).
- **On a search, `__none__` needs the majority** (`NONE_MIN`, 0.5). It shares one
  distribution with the nodes, so on a request several nodes could hold it is often the
  largest single option while the nodes together are far ahead. Below 0.5 the best node is
  the pick. An ingest takes `__none__` as said and returns 400: a search checks its route
  against the items, a filing has nothing to check it against, and a refusal turned into a
  pick was filed in the wrong domain as often as not.
- Past `FLAT_MAX_NODES` (254) nodes, or `FLAT_MAX_MENU_BYTES` (74 KB) of menu text, the menu
  is **recalled** (`recall_menu`) from two sources, both bounded by what one choice can read:
  - the **coarse map** — one decision-model choice over the deepest level of the walk's tree (plus any
    shallower leaves) that one choice can name. Its best nodes are opened whole: until they
    cover `COARSE_MASS` (0.95) of the probability, at most `COARSE_BRANCHES` (8), none below
    `COARSE_FLOOR` (0.02) but the first. It reads meaning, so a request with no word in
    common with the taxonomy (another script, a paraphrase) still reaches its branch. When
    even the first branching level is too wide, it is split into chunks asked as separate
    questions, each with its own `__none__`, in as few requests as the per-request window
    allows, all at once;
  - **BM25** (`src/recall.rs`) over each node's path, description, examples and the
    questions of its active items — `RECALL_LEXICAL` (30) matches. The index is cached in
    `AppState.recall` and rebuilt when `Store::generation` moves.
  Opened branches go in shallow levels first and leave room for the matches; every node
  brings its ancestors; the menu is in tree order. A pick whose subtree did not fit the
  menu has only been seen from above, so the walk repeats inside it (the pick stays a
  candidate) — one level deeper each round, so it ends.
- **No LLM is called.** The LLM settings are still saved, and `POST /api/llm/models` still
  lists models, but nothing reads them on a search or an ingest. The review of unsure picks
  that used them is gone: `settle` and `file_compare` answer the same doubt with the decision
  model, better and faster (see the table below).
- **A search ranks more than the routed subtree.** The pool also holds
  - the items of the four next-best nodes when the pick was below `RESCUE_BELOW` (0.9)
    (`RESCUE_NODES`; never the pick's own ancestors or descendants, and only a runner-up's
    own items when its subtree holds more than `RESCUE_MAX_ITEMS`, 64), and
  - the `RECALL_ITEMS` (20) items in scope that share the most words with the request,
    always, wherever they are filed.
  Most misses are sideways (a sibling, another branch): the answer is filed one node over
  from where its description points. On a private tree the answer was among the results for
  82% of answerable requests with the routed subtree alone and for 95% with the pool.
  Every item is ranked the same way; none needs a higher score for having come from outside.
- **The answer is settled apart from the ranking** (`Looker` in `src/engine.rs`). The first
  pass reads each item on its own, in a crowd of look-alikes, which is good for finding the
  few that matter and poor for telling them apart. `settle` puts the best six side by side
  with their answers in one call: a choice between them, asked in both orders (the evaluator
  leans toward what it reads first), settles the order. Whether to answer is a separate
  verdict, because a choice always has a winner: the mean of four readings that err
  differently — the answer read on its own, the first pass, how broad the request is, and
  that the choice did not say "none of them" — against `ANSWER_LINE` (0.60). A broad request
  that landed on a topic with branches below it favours that topic's own items
  (`OVERVIEW_BONUS`).
- **A request that asks two things is answered by two items** (`answered_between`). One item
  against the whole request is only ever half an answer, so the second look held with both
  halves in hand. Asked only when it is about to hold, so that a search that answers does not
  change: whether the request asks for several things, whether the six cover them between them
  (`COVERED`), and which part each one answers. The two answers lead, each scored on its own part.
- **Half an answer is an `alternative`, not `recommended`.** It is worth more than a hold and must
  not go out by itself.
  - About to hold with one part surely answered (`HALF_SURE`): that item leads as an
    `alternative`.
  - A clear first-pass winner skips the second look, which is what reads whether it answers *all*
    of the request. So every search asks beside its route whether the request asks several
    things (`asks_several`, `SEVERAL_ASKED`), a call nothing waits for, and only then is the
    winner read once more (`read_whole`). Its place and the answer stay; its role may drop.
- **A search about to hold looks once more** (`look_again`). The decision model picks straight
  from the questions filed in scope, whatever their node or words; what it finds is ranked and
  settled like the rest, against a higher line (`RETRY_LINE`, 0.65).
- **`score` and `role` say how surely an item answers.** `score` is 0 to 1 for every item: the
  second look's reading of that one answer, or the first pass's for an item the second look did
  not read. `abstained` is its own verdict; no line on `score` reproduces it. The first item of an
  answered search is never a `reference`.
- **Neither rises down the list** (`level`). The order is the verdict and the readings do not
  always follow it, but clients sort by both: each row is held to the one ahead of it, so that a
  sorted list is the same list.
- **A doubtful filing is compared by what the nodes hold** (`file_compare`). Twin nodes carry
  near-identical descriptions; what tells them apart is the items inside. The eight likeliest
  nodes and those of the eight closest items each show the six items they hold that are
  closest to the new Q&A, answers included, asked in both orders and multiplied with the first
  choice. "None of these" at `FILE_REFUSE` (0.25) refuses the filing. `trace.router` is
  `file` then, with a `file compare` and a `file settle` step.
- **A look never costs what was already there.** Each one runs inside `within`: past its
  budget (a tenth of `DECISION_TREE_RUN_TIMEOUT_SECS`) or on an error it logs a warning and the
  result before it stands — the first pass's own verdict (`HOLD_BELOW`), the hold, the first
  pick. Such a search is not cached, and its `run` line says `look=failed`.
- **A refusal is checked against the items.** When the route says `__none__`, the word
  matches are still ranked and settled. If one answers, the search lands on that item's
  node (`leaf_id`, `path`), as it does when the route was unsure (`LANDING_BELOW`, 0.8);
  `trace.leaf_id` keeps the route's own verdict. If none does, `leaf_id` stays `null`.
  `descent_done` is sent once the landing is final, so every event and a cached answer say
  the same `leaf_id`.
- **Requests are sized before they are sent.** The evaluator refuses more than 250,000 bytes
  or 65,536 tokens. `execute` keeps the latest 16 KB of the conversation
  (`CONTEXT_MAX_BYTES`), every list is cut by count and by bytes, and the scripted evaluator
  refuses what the real one would, so a test catches a call that can grow too big.
- A decision API key is required. Search and ingest return 400 without one.
  `GET /api/health` → `evaluator` is `decision` or `unconfigured`. That field is the ranker,
  not which router ran.
- Item **ranking** always uses the decision model, over every active item in the pool, in batches of up to
  32 items and 24 KB (`RANK_BATCH`, `RANK_BATCH_BYTES`), four calls at a time, in order.
- Nothing routes or ranks by word overlap. BM25 only proposes: menu entries, the questions
  a node shows, and candidates for the pool and the filing comparison. The decision model makes every decision. The
  level-by-level beam is gone (0.10): it lost a leaf as soon as one level guessed wrong,
  and the coarse map made it unreachable. `beam_width` is accepted and ignored.
- Every model call leaves a `usage` event on the run's stream (`source`, `input_tokens`,
  `output_tokens`); the eval runner reads its cost from them.
- Every finished run leaves one `run` log line: mode, root, where it landed, the route's
  probability, pool size, which look settled it (`first`, `second`, `parts`, `last`, `half` or
  `failed`),
  `abstained`, the top item and its score, milliseconds, and the first 200 characters of the
  request (`DECISION_TREE_LOG_QUERIES=0` leaves the text out). That
  line is what this server knows about how it is used; without it nothing here can be
  measured against real requests.
- A search is cached (`AppState.results`, 1,024 results, 10 minutes) under its text,
  context, `root`, `start_node`, `limit`, `Store::generation` and `DecisionClient::generation`.
  Any write to the taxonomy or an item, and any settings change, moves a generation, so a
  stale result never comes back. A hit emits `cache_hit` and makes no model call. The eval
  runner turns the cache off: every case is measured.

### What only a search does

A search can afford to be generous and an ingest cannot: a search's route is checked by the
ranking that follows, and a wrong landing still finds the answer in the pool. An ingest's
route *is* the result. So three things are a search's alone, each measured both ways (what an
ingest has instead is the comparison of what the likely nodes hold):

| | search | ingest |
|---|---|---|
| Filed questions in the menu | yes: right node 69.5% → 84.9% at 1,902 nodes | no: filed right 126–127 of 160 without, 118–122 with |
| `__none__` below 0.5 becomes the best node | yes: refused private requests 43 → 29 | no: the pick it turns into is a weak guess |
| A refusal checked against the items | yes: 21 → 1 with no result | nothing to check against |

### What was measured and not kept

Each of these looked right and was wrong on the data. Do not bring one back without a
paired run on all three sets.

| Idea | What happened |
|---|---|
| A companion Noul for scope ("is this about what the tree covers?") instead of `__none__` | Caught 23 of 38 out-of-scope requests where `__none__ ≥ 0.5` catches 32 |
| A second "scope check" call on an unsure pick (below 0.85) | Refused nothing the menu had not already refused, on any set; removed |
| One state field for the request instead of `conversation` + `current_request` + `background` | Ranking fell: E2E −5.7pp on the 1,902-node set |
| Naming an item by its place (`items[3]`) in the ranking questions, or spelling out Noul/Score criteria | E2E −6pp golden, −12pp on the 1,902-node set |
| A score floor for items the route did not pick (0.75) | Dropped one right answer in six on the private tree |
| 40 word matches instead of 20 | No better; more look-alikes to rank |

The rows below are from the 2026-12 accuracy work: 3,643 development searches (2,558 on the
1,902-node benchmark, 479 on a private tree, 303 golden, 303 golden `sparse`) and 1,255 filings,
paired
(`+` gained, `−` lost).

| Idea | What happened |
|---|---|
| An LLM reviewing unsure routes | Searches 91.8% → 91.9%, filings 94.5% → 95.1%, for seconds of tail latency. On 914 searches of a private tree nobody had tuned on 83.4% → 83.5%. The looks that replaced it gave 95.8% and 97.3% |
| An LLM breaking the second look's close calls, or voting on a filing | +16/−6 (p=.053), nothing on unseen requests (+5/−4); +7/−6 on unseen filings |
| Asking the route again, shuffled or repeated, and averaging | The same request gets the same answer; shuffled orders moved nothing (landing 89.6% → 87.9–88.8%) |
| Multiplying the coarse map into the final choice, or summing parents and children | Landing 87.1% → 82.5%; −1.7 on the private tree |
| Running the likeliest nodes against each other before the ranking | +49/−16 alone, +19/−18 once the second look is there |
| Scanning every node in eight parallel lists | +12/−8 for 2.6 times the tokens |
| Naming the children on the coarse map | +15/−8 (p=.21) for 22% more tokens |
| Fusing route probability and first-pass scores into a better first order | +16/−18: the second look sets the order anyway |
| Three wordings and seven weights for the hold instead of one wording and equal weights | +19/−22 |
| The hold without "is the request broad" | +10/−27 (p=.01): the strict reading refuses an overview sent for a broad request |
| Rewriting the rules or the descriptions of a tidy tree | Filings −4.0 to −6.5 on the 1,902-node benchmark |
| Three separate guards against a filing from outside the tree | 93.6% refused against 93.3% with the one line on the comparison's "none" (both at the 0.15 of the time) |
| That line at 0.15 instead of 0.25 | Refused 55 of 1,784 made-up filings that belong in the tree against 21, most of them announcements and event notices, for 8 more of 331 from outside |
| BM25 in the filing score | +5/−4, and it breaks invariant 11 |
| Reading "it sets you right" and "check it there" as answers before a hold (`covered` reworded, line 0.6, one-part requests too) | +28/−1 on the sets it was made on. On 914 unseen questions about the private tree it brought back none and answered 15 with nothing filed: 93.7% → 92.0% (92.8% at a line of 0.7) |
| An LLM reading the three best items before a hold | Brings back 65–87% of the wrong holds (102 of 117 in development, 41 of 63 and 11 of 14 on unseen new fields), and answers 49 of 173 right holds on unseen questions about the private tree: 29 of those replies fit, 17 in part, 3 not at all |

### Evaluator limits & threshold calibration

Measured against the live System One API. Each limit was a 502 on every search before it was
made a constant.

- Default endpoint is `https://api.liquid.ai/decisions` (`POST {base_url}/v1/systemone`)
  and default model is `d1.3-ultra`. Both can be overridden per deployment via DB settings
  (`decision.base_url`, `decision.model`) or boot env (`DECISION_TREE_INIT_BASE_URL`,
  `DECISION_TREE_INIT_MODEL`).
- One `choice` question takes at most **255 options** (256 is HTTP 422), so a forest walk
  names at most 254 nodes plus `__none__` (`FLAT_MAX_NODES`).
- One **request** has to fit **65,536 tokens** and **250,000 bytes** of text, conversation
  included (`d1.3-ultra`; past either it is HTTP 422). Korean runs at about four bytes a token.
  The engine keeps a menu under 80 KB (74 KB of node labels, 6 KB of filed questions), a filing
  comparison under 100 KB, a ranking call under 24 KB, the menus of one request under 160 KB
  (`REQUEST_MAX_BYTES`) and the conversation under 16 KB. Earlier models read about 32K tokens
  a question.
- A 4xx from the evaluator (400, 401, 402, 403, 404, 413, 422) is never retried, so size
  things before the call, not after. 408, 429, 5xx (502/503/504/529), a dropped connection
  and a reply cut off mid-body are tried again, three attempts in all: the wait is what
  `retry-after` asks for, else 250 ms doubling, never more than 5 s, with a quarter of it
  randomised so calls that failed together do not return together. A reply that arrives whole
  and does not read as a judgment is not tried again.
- First-pass reading: `relevance * 0.7 + (directness / 2.0) * 0.3`, 0 to 1. The order of the
  first pass adds `LEVEL_BONUS` (`0.10` when the pool competes across nodes and the item sits
  on the landed node); no response shows it.
- The second look's lines, on the 3,643 development searches: `ANSWER_LINE = 0.60` (0.60–0.62
  is flat, a point worse at 0.54 or 0.66), `RETRY_LINE = 0.65` (0.64–0.68 is flat: 16 answers
  brought back, none of them wrong; at 0.60 it is 19 and 3).
- Its role lines are 0.80 and 0.55 on the reading of the one answer. Of the answers it calls
  `recommended` 99.1% are right on the 1,902-node benchmark, 98.8% on the private tree, 100% golden
  and 98.4%
  `sparse`.
- The first pass's own lines only decide when the second look did not come back. Calibrated on
  `d1.3-ultra` across `golden standard` (444 searches), `golden sparse` (444 searches, 264
  unanswerable), and `large full` (189 sampled searches on the 1,902-node tree):
  - `HOLD_BELOW = 0.80` — `standard` E2E 98.9% (ans 98.9%, unans 98.5%), `sparse` E2E 89.4%
    (ans 98.3%, unans 83.3%, vs 72.7% at 0.55), `large` E2E 94.2% (ans 94.6%, unans 90.9%,
    vs 77.3% at 0.55). Going to 0.82 drops `large` E2E to 92.6% (false abstain 4 → 7).
  - `RECOMMENDED = 0.85` — keeps `grade=2` recall at 95.8–97.8% while lifting `recommended`
    precision to 99.3% (`standard`) / 83.8% (`sparse`) / 94.6% (`large`) and holding `grade=0`
    leakage to 0.1–1.1%.
  - `ALTERNATIVE = 0.55` — peaks relevance precision on `large` (16.5%) and keeps 54.0% on
    `standard` while cutting `grade=0` noise by more than half vs 0.40.

Result roles: `recommended` (0.80 or more in the second look, or a clear win in the first pass),
`alternative` (0.55 or more; the least an answer gets, the most an unread item gets), else
`reference`. `abstained: true` makes every item a `reference`. `leaf_id: null` means outside the
tree: the route refused and no item answers.

## Where code goes

Ingest is two steps. The server files a draft (`status=draft`, invisible to search) and
returns its `item_id`; publishing is a separate call with `auto_publish: true`. Discard a
draft with `DELETE /api/items/{id}`.

| Change | File | Do not put it in |
|---|---|---|
| Descent, coarse map, the search pool, ranking, the second and last look, abstain, the filing comparison | `src/engine.rs` | HTTP handlers, UI |
| BM25 recall indexes over the taxonomy and the items | `src/recall.rs` | `src/decision.rs` (no network here) |
| Search result cache | `src/cache.rs` | |
| Decision model calls, listing an LLM's models | `src/decision.rs` | Anywhere else — this is the only network call |
| Routes, auth, OpenAPI serving | `src/http.rs` | `src/engine.rs` |
| SQLite schema and queries | `src/store.rs` | |
| Secret encryption, key hashing, sessions | `src/secret.rs` | |
| `AppState`, boot env seeding | `src/lib.rs` | |
| Port, paths, process | `src/main.rs` | |
| Screens, in-flight state | `static/lab.js`, `static/lab.css` | Server-side product copy |
| Machine contract | `static/openapi.json` (hand-maintained) | The server does not generate it |
| Seed content | `data/seed.json` | Core source files |

Domain and product concepts belong in `data/seed.json` or bootstrap fixtures only.
`src/engine.rs`, `src/recall.rs` and `src/decision.rs` stay domain-free.

## Invariants

1. The evaluator receives the **full context** — current request, prior `context` turns,
   ancestor path, sibling descriptions, and the filed questions that share the request's
   words. Never a bare sentence. Past 16 KB the oldest turns go first.
2. `start_node` is optional. `search` and `ingest` must work with it unset.
   `root` is optional too. Unset `root` is the whole forest. Set `root` scopes the
   same descent to that node's children. Settings and keys never take a `root`.
3. `mode` is `search` or `ingest`. Do not add `classify`.
4. `__none__` must be able to win wherever a walk may abstain (a forest or `root` walk): in
   the menu, in each chunk of a split coarse map, and in a filing comparison. It is always the
   last option. On a search it wins the menu only with the majority; on an ingest whenever
   it is the pick.
5. A recalled menu brings every node's ancestors along, so a walk can always stop at a
   parent; a pick whose subtree was cut from the menu is walked into, never dropped.
6. Ingest without `auto_publish` is a draft and must stay out of search results.
7. The taxonomy lives in SQLite. `AppState.nodes` is a cache that `reload_taxonomy` refreshes.
8. Never commit secrets: `data/.decision-tree.key`, `data/.decision-tree.salt`, `.env`, `data/*.db`.
   This repository is public, so also keep out private hostnames, local paths, and anything that
   identifies a private deployment: in code, docs, commits, PRs, and `--note`.
9. Keep the UI out of the core and the core out of the UI.
10. `DecisionClient::script_choices` exists for unit tests and the `eval` example's mock router
    (a `~id` script entry picks `id` at 0.5 and `id@p` at `p`, to reach the paths an unsure
    route takes; a script that picks `__none__` also scores every item low; `question=value`
    answers one question by name; `fail:question` and `hang:question` break the calls that ask
    it). It is compiled into the binary but unreachable over HTTP. Keep it that way.
11. Word overlap never decides. `src/recall.rs` proposes; a model disposes. A lexical match
    that skips the ranking, or a score adjusted by BM25, breaks this.
12. A constant in `src/engine.rs` carries the measurement that chose it. Change the number
    and the comment together, from a run, or not at all.
13. A look past the first result (`within`) may improve it or leave it, never lose it. A new one
    needs a test with `fail:` and `hang:`.

## Auth

1. `GET /api/setup/status` needs no token.
2. `has_server_key: false` → **open mode**: every endpoint is reachable without a token.
3. `has_server_key: true` → `Authorization: Bearer <token>` or 401.
   Log in with `POST /api/auth/login`. Five wrong passwords in a row start a backoff
   (1 s doubling to 60 s, `429` + `Retry-After`, in memory, `LoginGuard` in `src/store.rs`).
   The password is stored as an Argon2id hash (`v2:`); an older SHA-256 hash (`v1:`) is
   replaced at the next good login.
4. Integrations get their own revocable API keys from `POST /api/keys`.
   Do not hand out the login password or the decision API key. A key reaches the data endpoints
   only; settings, `/api/keys`, `/api/llm/models` and `/api/seed` need a login session and
   answer a key with 403 (`require_admin` in `src/http.rs`). A key that could mint keys
   would outlive its own revocation.
5. Runtime secrets are owned by the database. `DECISION_TREE_INIT_*` and `LIQUID_API_KEY`
   fill **empty slots at boot only**.

The decision API key and the LLM token are different things, and both belong with models.
The login password and integration API keys belong with the server. The decision API key is
required: routing, ranking and filing all post to the configured System One endpoint (default:
Liquid AI `https://api.liquid.ai/decisions/v1/systemone`, model `d1.3-ultra`). The LLM base URL,
token, and model list models and do nothing else.

## Deployment safety

- The default bind is `127.0.0.1`. With `DECISION_TREE_BIND` set to anything else, the server
  **refuses to start in open mode** — set `DECISION_TREE_INIT_SERVER_KEY` (6+ characters) or
  `DECISION_TREE_ALLOW_OPEN=1`. Without that guard any caller could claim the login password through
  `POST /api/setup/server-key`, reset the seed, and read settings.
- `POST /api/seed` requires `{"confirm":"RESET"}` and deletes all categories and items.
  Never call it against a live database without explicit instruction.
- Boot also fails fast when `DECISION_TREE_STATIC_DIR` has no `index.html`, and a handler panic
  returns a JSON 500 through `CatchPanicLayer` instead of dropping the connection. Every
  `/api` error, including extractor failures, comes back as `{code, detail}`.
- Security-relevant changes (first-run password, login, settings, key issue/revoke, seed
  reset) leave a log line. Names and ids only, never values.

## Known gaps

Verified against the current code. Do not assume the rest of this document hides these.

| Severity | Issue |
|---|---|
| Medium | **A search can still answer with a related item when the knowledge base has no exact answer.** On 914 questions about a private tree nobody had tuned on, the second look raised the unanswerable ones rightly held from 49% to 83%; one in six still came back answered. Read `role`: only `recommended` is an answer to send as it is. |
| Medium | **The first pass scores an item higher when weaker look-alikes are ranked beside it**, and the pool always has some. It only picks the six the second look reads, unless one of them wins it clearly. |
| Medium | On the 1,902-node benchmark (`eval/large`), remaining misses are mostly sideways between nodes whose scopes overlap. The benchmark's labels are strict and its domains overlap by design, so part of the gap is label noise. |
| Medium | **A tidy small tree holds a little more than it should.** Golden went 98.7% → 97.4% on the development searches, 5 of the 8 misses held although the answer was there. |
| Medium | A filing whose first pick is 0.7 or more is never compared, so what refuses a Q&A from outside the tree does not see it. Of 200 Q&As from a neighbouring subtree 23.5% are still filed (28.5% by the first choice alone). `FILE_REFUSE` at 0.15 would let in 17.5% and refuse announcements that belong. |
| Medium | **Some requests are held although their answer is filed.** The second look asks whether an answer settles the request, and an answer that does so indirectly reads as one that does not. Asking whether something wrong one was told is true, starting from a wrong premise, asking yes or no, and asking what comes next are held 25–45% of the time (5–14% without the second look). Two ways to bring them back are in the table of what was not kept, and both let more through than they save. |
| Low | Whether a request asks several things is a reading too. 3 of 254 that ask two fall under `SEVERAL_ASKED`, and a call that is not back when the first pass is counts as no. Of 83 on a private tree with both answers filed, 12 lead with `recommended` items that cover only one. |
| Low | **Filed questions in the menu help a search and not an ingest**, so only a search sees them; an ingest compares what the likely nodes hold instead, once its first pick is doubtful. |
| Low | The pool can bring in an item from a neighbouring domain that reads like the answer (a lost *personal* card for a lost *company* card). On tidy small trees that costs a few cases; on larger sets the pool wins by far more than it loses. |
| Low | Every line and weight is calibrated to `d1.3-ultra`. If you switch `decision.model` or upstream updates the model, re-run the evals and re-check them. |
| Low | The coarse map costs one more evaluator call for every request on a scope past 254 nodes, and a pick whose branch was cut repeats it inside that branch. Not measured beyond 1,902 nodes. |
| Low | The numbers of `look_again` (800 items, 254, 508, 200 a list, 0.85, 0.02, 10) were measured as one set and not one by one. |
| Low | The run log grows without bound (about 300 bytes a run) and holds request text. Rotate it; `DECISION_TREE_LOG_QUERIES=0` drops the text. |
| Low | The search result cache (`src/cache.rs`, 1,024 results for 10 minutes) is per process. Several processes behind a balancer each keep their own. |
| Low | Ranking loads every active row in the landed subtree (plus up to 64 rows from each of four runners-up and 20 word matches) and scores it in batches of up to 32 items / 24 KB, four at a time. A 2,201-item subtree is about a hundred calls. Fine at seed scale; not a plan for tens of thousands of rows under one node. |
| Low | A degraded evaluator call still makes up to three attempts (the first try and two retries) before the run deadline trips. |
| Low | Re-sending the question of a *published* row without `auto_publish` turns it back into a draft, so it leaves search until it is published again. The golden set counts this as `live_demoted` and expects it; a separate pending revision would need a schema change. |
| Low | The login backoff is global, not per client: someone who keeps guessing can keep the door mostly shut. A session that already exists is unaffected. |

## Common mistakes

1. Answering from `items[0]` without reading `abstained` and its `role`. An item's `category_id`
   need not be `leaf_id`: the pool reaches past the routed subtree.
2. Reading `evaluator: "unconfigured"` as an upstream outage. It means no decision API key is saved,
   and `/api/run` will return 400 until one is.
3. Treating `ingest` as a save. The default is a draft. Passing `item_id` files the row where
   it already is: to move it, pass `start_node`.
4. Editing a route without updating `static/openapi.json` and `docs/api.md`.
5. Growing the seed without describing siblings. Siblings must be mutually exclusive,
   and each `description` should say how it differs from its siblings. A search can find
   an item its node's description does not mention; an ingest cannot file by it.
6. Adding a second runtime, a `classify` mode, or a new default port.
7. Reading a public benchmark as your accuracy. Measure on your own tree and requests.
8. Comparing a run with one recorded under another model release, or two single runs
   without pairing them.
