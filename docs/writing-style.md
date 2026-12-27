# Documentation maintenance and writing style

These rules govern maintained documentation, plans, commit messages, PR and
issue drafts, code comments, operator diagnostics, handoff notes, and
MCP-facing text sent to calling agents (endpoint instructions, tool and
parameter descriptions, tool-call result notes and hints, and MCP errors).
For MCP-facing conventions and inclusion criteria, follow
[tool documentation](agent-sources.md#tool-documentation) alongside this
guide, [AGENTS.md](../AGENTS.md), and
[the independent review workflow](workflows/review.md).

## Maintain current documentation

- **Human-facing vs. reference guides:** [README.md](../README.md),
  [README_ADVANCED.md](../README_ADVANCED.md), `docs/usage/*`,
  [examples/README.md](../examples/README.md), and
  [docs/public-swap-demo.md](public-swap-demo.md) are human-facing operator
  documents and must stay readable without implementation context. Keep them
  task-oriented, short-paragraphed, and free of misplaced reference detail,
  unexplained jargon, internal identifiers, agent-directed instructions, and
  test or probe narratives. Every human-facing section serves one purpose:
  explain what an operator chooses, why it matters, and what to do next, and
  link to the owning reference guide for exact contracts and edge cases.
- **Tool rules placement:** Keep tool requirements, usage rules, and recovery
  directives in MCP-facing instructions and tool descriptions rather than human
  guides, because calling agents read MCP tool metadata and manual operator
  workarounds drift out of date. Human guides describe those rules rather than
  telling operators to work around routine tool requirements manually;
  point-of-action security warnings (such as prompt-injection risks on
  irreversible cryptocurrency transfers) remain permitted.
- **Single ownership and in-place updates:** Maintained guides, example and
  deployment READMEs, and provider caveat files describe current behavior,
  support boundaries, and durable limits. Update the owning section in place
  and remove superseded claims.
  - Place each rule, caveat, and detail once in its owning section, integrated
    into the surrounding structure, and link from elsewhere (a brief safety
    reminder linking to the owning section is fine at the point of action).
  - Never append new topics to the bottom of a file or under an unrelated
    heading (readers miss them when looking under the owning topic), never
    duplicate reference tables across two guides (duplicated copies drift out
    of sync), and keep test notes in verification sections rather than operator
    setup sections. When a policy, feature flag, or schema changes, search
    across all maintained docs to remove every stale copy in the same change.
- **No journals, archives, or test-internal narration:** Keep changelogs, dated
  test journals, probe or sample narratives, "what was true before" histories,
  "initially", "later", and "retested" sequences, and retired plan phase or
  checkpoint codes out of permanent docs.
  - Summarize testing contracts, boundaries, and entrypoints rather than
    narrating individual unit tests' internal mocks, semaphores, or assertion
    order; test internals churn frequently and obscure the stable contract
    being verified (test source files own their own mechanics).
  - Git history and ignored `target/` or private external storage carry
    chronology and generated metrics or reports; active plans carry unfinished
    decisions and evidence, and completed plans yield maintained guidance plus
    focused unfinished work. Do not create implemented-plan archives or dated
    handoff docs (completed plans retained at the user's request stay marked as
    references).
  - Runtime sequencing (such as "first use activates X; a later
    replacement...") and factual dates (data-as-of dates, legal dates, version
    or commit pins, and captured-evidence identifiers) remain valid where they
    explain a current fact.
- **Provider caveats and examples:**
  [providers/CAVEATS.md](../providers/CAVEATS.md) states each provider's
  current support boundary and open uncertainty, not the probes that discovered
  it; shared contracts may use cross-provider sections. Keep
  deployment-specific selections, exclusions, and curated alternatives in the
  example guide with a brief justification linking to the owning caveat rather
  than restating the full contract in both places.
- **Keep guides current, not backlogs:** Track accepted unfinished findings in
  an active or deferred plan with a concrete next action and acceptance
  criteria. Maintained guides state current behavior and limitations, linking
  to a plan only when work is genuinely scheduled. Document why a rejected
  proposal was declined instead of adding perpetual revisit notes.
- **Qualification status and financial evidence during cleanup:** Preserve
  concise, attributable qualification status (version or source pin, platform,
  checks establishing the contract, missing coverage, and limits), and store
  generated reports, audit inventories, metrics, and private financial ledgers
  in ignored local paths (such as `target/`) or private external storage.
  Documentation or Git cleanup never alters or deletes private financial
  ledgers and never permits replaying past spending: move qualification
  evidence to its owning private report before removing narrative detail from
  maintained docs.
- **Revising documentation:** Preserve current procedures, recovery steps,
  error conditions, security and financial boundaries, and qualification limits
  while removing superseded or redundant detail.
  - When condensing prose, do not merge distinct commands, output modes (such
    as `--json` vs. text), or example deployments into one generalized claim
    that blurs their differences. Keep every documented command runnable
    (including required flags such as `--ignored`, `--run`, or
    `--network-config`).
  - Verify factual claims against the implementation, pinned dependencies, and
    downstream checkouts in `reference_repos/` when present.
  - Before renaming headings, editing code blocks, or changing diagnostic
    wording, check existing consumers, including inbound links, scripts,
    `reference_repos/`, and TOML `guidance` anchors.

## Writing style

- Write directly in plain English for human readers, using one meaning per word
  within a document or diagnostic, and be concrete at the reader's level of
  detail. State the behavior, setting, command, or failure mode directly rather
  than using vague shorthand, invented jargon, or bureaucratic pseudo-legal
  framing (for example, "the affected operation", "captured policy
  eligibility", "historical completion authority", "truthful current behavior",
  or "does not certify the candidate").
  - Say what the code does ("does not retry", "rejects the replacement",
    "requires confirmation"), reserving terms such as "authority", "claim", and
    "proof" for concrete financial, cryptographic, or protocol mechanisms.
  - Use file paths, function names, and implementation details in commit
    bodies, code comments, and maintainer docs where they clarify the change,
    without turning prose into pseudocode.
- State what a feature does rather than piling up defensive negative
  disclaimers about what it does not do or does not prove. State a shared scope
  limit or qualification boundary once at the top of a document or section
  rather than repeating the same boilerplate caveat after every subsection or
  list item. Only add inline caveats that prevent a concrete misunderstanding
  or safety mistake.
- Keep internal process and testing terms (such as `qualified`, `unqualified`,
  `sampled`, `live-verified`, qualification runs, replay branches, cleanup
  passes, or plan phases) out of MCP-facing text, user-facing docs, code
  comments, commit messages, and upstream PR and issue drafts. Keep opaque
  audit or review finding identifiers (for example, `F9`) out of permanent
  docs, MCP-facing text, user-facing docs, code comments, commit messages, and
  upstream PR and issue drafts, because they lose all meaning to calling
  agents, operators, and future maintainers once the review thread or plan is
  gone.
- Omit filler qualifiers (`"ordinary"`, `"applicable"`, `"disposable"`,
  `"harmless"`, `"affected"`, `"actual"`, `"deliberate"`, `"relevant"`,
  `"truthful"`, `"honest"`, `"usable"`, `"real"`) that add ambiguity without
  distinguishing concrete behavior. Use distinguishing adjectives (`"selected"`,
  `"configured"`, `"native"`, `"existing"`, `"matching"`, `"explicit"`,
  `"saved"`, `"current"`, `"authored"`, `"retained"`) only when they separate
  two concrete cases in context (such as a `retained` wallet role, a
  `configured` value vs. a built-in default, or `native` ZEC vs. a foreign
  asset).
- Write complete, grammatical sentences with articles (`a`, `an`, `the`) and
  clear active subjects. Avoid clipped telegram-style prose, dangling modifiers
  (write "`x402_treazury` refuses the route rather than raising the ceiling",
  not "the route is refused rather than raising the ceiling"), and `+` used as a
  prose conjunction (write `and` or `with`).
- Do not stack nouns or modifiers into dense noun-chains (such as "managed
  wallet funding recovery qualification check" or "deferred catalog startup
  policy enforcement") that obscure which word modifies which; break them into
  clear subject-verb clauses.
- Do not pack multiple concepts into slash-joined compounds (such as
  "balance/quote/swap/claim reconciliation", "policy/credential/storage
  validation", or "refund/retry", "source/listener", "outage/recovery") that
  blur whether items are alternatives, combinations, or separate failure modes.
  Spell out separate items with commas and conjunctions, or split them into
  bullets. Reserve slashes for file paths, URLs, `owner/repo` names, and
  standard protocol or identifier forms such as `HTTP(S)`, `UID/GID`, or
  `IPv4/IPv6`.
- Keep paragraphs short (generally 1-4 sentences, one idea per paragraph) and
  keep Markdown table cells concise as rendered (a short phrase, 1-2 sentences,
  or 1-4 primary links per index cell -- never multi-paragraph walls of text).
  Break multi-part details, options, and edge cases into headings, tables, or
  bulleted lists with clear lead-ins.
- Always use the Oxford (serial) comma (`a, b, and c`) to prevent grouping
  ambiguity in lists.
- Use plain ASCII punctuation and symbols instead of Unicode special
  characters so docs, diffs, terminals, and logs stay portable and searchable
  without encoding or copy-paste issues. Avoid curly quotes, em and en dashes,
  ellipses, arrows, multiplication signs, box-drawing characters, and
  decorative symbols; use ASCII equivalents such as `"`, `'`, `-`, `--`, `...`,
  `->`, `x`, and ASCII diagrams instead. Exceptions are non-English text,
  English loanwords that keep their diacritics (such as "protégé"), and
  verbatim quotes of external text or UI literals.
- Enforce clear tense boundaries:
  - Maintained docs, READMEs, and code comments describe **current** behavior
    in present tense. Do not narrate prior code states, how the code evolved,
    or investigation chronology (concrete upgrade or migration steps and
    factual provenance such as version pins or submission dates remain valid
    where they help readers).
  - Commit messages and PR descriptions state the prior bug or limitation in
    **past tense** and the new behavior or fix in **present tense** so readers
    can immediately separate the broken prior behavior from the new contract
    (for substantial bugs or limitations, use two body paragraphs: the prior
    problem in past tense, then the fix in present tense; optional for routine
    doc or plan updates). Never describe both the old broken state and the new
    state in present tense.

## Metaphors and imprecise words

A metaphor is allowed when it is the externally defined name of a concept that
a reader can look up outside this project (for example, `trust boundary` or
`handshake`). Test: could it be the title of a section in a reference book
about the subject? Do not use a metaphor when it decorates a concept that
already has a plain name.

Replace a metaphor or vague word when any of these holds:

1. **A plain word has the same meaning:** Code is not `wired`; it is connected,
   invoked, enabled, or configured -- use the word that states what happens.
   You do not `hit` an endpoint; you send a request to it.
2. **The word rates the code instead of describing it:** A `sanity check` says
   how much the author trusts the check, not what it checks. Words like
   `quick`, `simple`, and `best` fail the same way (use concrete comparisons
   or state what the check does).
3. **The word is less exact than the thing it names:** `byte-level surgery` does
   not say which bytes change. A `generous` timeout does not say how long or
   what boundary it protects.
4. **The word is borrowed jargon when a common word means the same thing:** A
   `gloss` is a definition. A `corpus` is a set of files.

An approved term can still be wrong in context. Use it only where its
definition holds, and check [Approved terms](#approved-terms) before replacing
a word.

## Target writing style examples

- Avoid: "`wallet preview` compares pure validated assignments with one
  read-only public metadata snapshot, including while serving. It grants no
  authority and does not authenticate encrypted contents."
  Prefer: "`wallet preview` compares your config's wallet assignments against
  the wallet's public metadata without modifying state or unlocking encrypted
  keys, and works while serving."
- Avoid: "Configured policy applies on restart; rename itself grants no
  allocation or funding. With no managed profiles startup skips
  `configure_profiles`, preserving saved group enablement."
  Prefer: "`wallet rename` updates the group name on disk without allocating or
  funding wallets; the server picks up the new name on restart."
- Avoid: "Ordinary USDC payment selection treats balances/price hints as
  advisory; current payer ownership and explicit amount authority govern
  signing without triggering allocation/funding traversal."
  Prefer: "Payment selection uses cached balances and price hints as estimates,
  while payer ownership and the payment cap govern signing; insufficient funds
  never trigger wallet creation or funding."

## Approved terms

Use these terms with their defined meanings so financial, security, and
operational claims stay unambiguous:

### Project and financial domain

- `Ironwood` -- the supported Zcash shielded pool in `x402_treazury`; Sapling,
  legacy Orchard, and transparent wallet receiving or shielding are rejected.
- `journal` -- the durable persisted record of accepted payment or funding
  inputs, signed bytes, original identities, and liabilities written before
  external disclosure.
- `funding claim` -- a managed wallet's one-time initial funding eligibility,
  consumed by its first positive USDC observation.
- `advisory balance` -- a cached balance or price hint used to rank or estimate
  payment selection, without authorizing top-ups or overriding chain truth.
- `reserve generation` -- a monotonic slot identifier tracking each
  reserve-slot transition (such as promotion, slot disablement, automatic
  release, or offline operator release) and separating a prior or displaced
  reserve claim from its replacement.
- `fail-closed`, `fail closed` -- reject or block an operation when required
  validation, policy, or transport isolation cannot complete, without falling
  back to a weaker transport or policy.

### Security

- `trust root` -- the root of a verification chain. Use it instead of
  `trust anchor`.
- `TOFU` -- Trust On First Use: an operator decision to pin an observed key,
  signer, or measurement without an existing trusted reference.
- `trust boundary` -- the line separating code, data, or network contexts with
  different privileges or verification guarantees.
- `attack surface` -- the set of entry points an attacker can reach.
- `defense in depth` -- a check of a different kind that still enforces
  security or safety when another check or component fails (for example,
  centralized public-destination egress checks backing up caller URL
  validation). Not `double enforcement` -- re-checking the same property in a
  second place or mirroring one limit with another (such as duplicating ZEC
  capital limits from USDC reserve targets), which drifts and duplicates
  ownership. Check each property in one place with clear ownership, then rely
  on it as an invariant downstream.
- `cache poisoning` -- writing an attacker-chosen value into a cache that other
  requests read.
- `security theater` -- a measure that gives the appearance of security without
  providing security. Use it only where the measure has no effect; describe a
  measure that helps an attacker directly.

### Systems and protocols

- `source of truth` -- the single authoritative location for a piece of data.
- `fast path`, `slow path` -- the branch taken when a cache or precondition is
  satisfied, and the branch taken when it is not.
- `happy path` -- the execution path where no error branch is taken.
- `thundering herd` -- many waiters proceeding at once when one shared result
  expires or becomes ready.
- `fan out` -- starting one unit of work per item concurrently.
- `thrashing` -- repeated eviction and refetch of the same cache entry.
- `sticky` sessions -- sending related requests to the same backend or session.
- `stale`, `fresh` -- in caching and derived-data contexts, outside or inside a
  validity window.
- `graceful shutdown`, `drain`, `in-flight` -- stop accepting new requests or
  connections, then finish work already started.
- `handshake` -- the TLS or protocol negotiation exchange.
- `magic bytes` -- the leading bytes that identify a file format.

### Adding a term

Show that the term is an established name under
[Metaphors and imprecise words](#metaphors-and-imprecise-words): it has a
definition shared outside this project (or names a core `x402_treazury`
concept), a reader can look it up, and no plain word carries the same meaning.
Add it to this section in the same change that first uses it, so the reviewer
decides both together.
